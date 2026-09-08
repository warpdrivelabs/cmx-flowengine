/**
 * approval-def-list —— 审批定义列表页（native_pages，两级入口的第一级）。
 *
 * 交互（对齐经典「组织机构树 + 流程表格」审批定义列表）：
 *   - 左卡片：生效组织树（/approval-defs/orgs + cmx-web-treeview，关键字过滤、单选）；
 *   - 右卡片：已发布流程 **cmx-revo-grid** 表格（关键字查询 + 行内「审批定义」操作列）
 *     + **cmx-pager** 分页（/flows 全量拉取，前端过滤 + 本地分页）；
 *   - 点操作列「审批定义」→ cmx-portal-app.openNode 打开**独立配置页** portal.flow.approval-def-config
 *     （并列门户标签页，initialContext 传 {orgId, defKey}），不在本页内切换视图。
 *
 * 数据契约（serde camelCase + SCREAMING_SNAKE_CASE，与 cmx-flow-model::approval 严格对齐）：
 *   flows = [{key,name,version,approvalNodes:[{id,name}],anyOrgConfigured}]
 * 配置页保存/删除成功后派发 window 事件 cmx-approval-defs-changed，本页监听刷新「审批配置」列。
 *
 * 主题：UI5 大主题 + Neo 皮肤双合规零硬编码（表格/分页/树均为 cmx 组件，自带 Neo 皮肤）。
 */

const CFG = {
  apiBase: '',
  fetchInit: { credentials: 'same-origin' },
  authHeaders: () => ({}),
  getUser: () => { try { return window.localStorage.getItem('cmx_user_id') || window.localStorage.getItem('cmx_username') || 'admin' } catch { return 'admin' } },
}
function configure (o) { Object.assign(CFG, o || {}); return CFG }
function currentUser () { try { return CFG.getUser() || 'admin' } catch { return 'admin' } }

const state = {
  hosts: new Set(),
  dam: { domain: '', application: '' },  // 从 workspace.context 取（框架注入），openNode 带给配置页
  orgs: [],            // 组织扁平行 [{id,code,name,parentId,path}]
  orgKw: '',
  selectedOrg: null,
  flows: [],           // 当前页流程（**后端分页**：/approval-defs/flows 传 page/pageSize/keyword/group）
  flowKw: '',
  page: 1,             // cmx-pager 当前页（后端分页）
  pageSize: 10,
  total: 0,            // 后端总数（回填 pager.total）
  groups: [],          // 流程分组 [{id,name,defCount,enabled}]（/definition-groups）
  selGroup: 'all',     // all | ungrouped | <分组id>
  orgsErr: '',
  flowsErr: '',
  _booting: false,     // 多宿主并发 mount 的首屏加载锁
}

const { escHtml: esc } = globalThis.__cmxDataComp
const { apiJson: _sharedApiJson } = globalThis.__cmxDataComp
const { showCmxToast: toast } = globalThis.__cmxDataComp

async function apiJson (url, options = {}) {
  return _sharedApiJson(url, { ...options, headers: { 'X-User': currentUser(), ...(options.headers || {}) } }, CFG)
}
function apiPost (path, body) {
  return apiJson('/api/flow' + path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body || {}) })
}

function hostRoot (host) {
  return host?.renderRoot || host?.shadowRoot?.querySelector('.native-page-root') || null
}

// ————————————————————— native-page 视图入口 —————————————————————

function mount (ctx, view) {
  const host = ctx && ctx.host
  state.hosts.add(host)
  if (host) { host.__apwView = view; host.__aplState = state } // __aplState 供调试/自动化透视，勿依赖
  // DAM 坐标：框架 openNode 注入 workspace.context；openNode 打开配置页时随行（F5 重建动态页用）
  try {
    const wctx = host && host.workspace && host.workspace.context
    const get = (k) => (wctx && typeof wctx.get === 'function' ? wctx.get(k) : undefined)
    state.dam.domain = get('domain') || (ctx.props && ctx.props.domain) || ''
    state.dam.application = get('application') || (ctx.props && ctx.props.application) || ''
  } catch { /* DAM 缺省为空，不阻断 */ }
  // 用 setTimeout 而非 requestAnimationFrame：门户 webview 渲染管线挂起时 rAF 永不触发，
  // 页面会停在「同步骨架、无绑定无数据」的假死态；宏任务不受渲染帧节流。
  setTimeout(() => {
    render()
    // 门户会为同一模块创建多个宿主实例（多 tab-pane 副本）：加锁保证首屏加载只跑一次，
    // 避免多宿主并发同接口请求互相踩；完成后 refreshAll() 会刷所有 host。
    if (state._booting) return
    state._booting = true
    loadOrgs().then(() => Promise.all([loadGroups(), loadFlows()])).finally(() => { state._booting = false })
  }, 0)
  return `<style>${styleCss()}</style><div class="apl">${pageHtml()}</div>`
}

/** 骨架一次性渲染；数据/标题/树变化走局部更新（grid/pager 元素不重建）。 */
function render () {
  for (const host of Array.from(state.hosts)) {
    if (!host || !host.isConnected) { state.hosts.delete(host); continue }
    if (host.__apwView !== 'content') continue
    const root = hostRoot(host)
    if (!root || root.__aplRendered) continue
    root.__aplRendered = true
    root.innerHTML = `<style>${styleCss()}</style><div class="apl">${pageHtml()}</div>`
    bind(root)
    bindTree(root)
    bindGrid(root)
  }
}

/** 组织标题 / 流程数据 / 树 的局部刷新（所有宿主副本）。 */
function refreshAll () {
  for (const host of Array.from(state.hosts)) {
    if (!host || !host.isConnected) { state.hosts.delete(host); continue }
    const root = hostRoot(host)
    if (!root) continue
    const titleSm = root.querySelector('[data-apl-sub]')
    if (titleSm) titleSm.textContent = state.selectedOrg
      ? `${orgName(state.selectedOrg)} · 选择流程后点「审批定义」配置各节点审批对象`
      : '选择组织 · 选择流程后点「审批定义」配置各节点审批对象'
    const errBox = root.querySelector('[data-apl-flowerr]')
    if (errBox) errBox.innerHTML = state.flowsErr
      ? `<div class="apl-err-row"><span>流程列表加载失败：${esc(state.flowsErr)}</span>
         <button class="apl-retry" data-act="reload-flows">重试</button></div>`
      : (!state.flows.length
        ? `<div class="apl-empty"><b>暂无流程</b><small>${state.flowKw ? '当前过滤无匹配，调整关键字后重试' : '流程请先在「流程定义」新建 / 发布'}</small></div>`
        : '')
    // 分组下拉同步（groups 异步加载完成后重填 options，保留当前选中）
    const gsel = root.querySelector('[data-apl-group]')
    if (gsel) {
      const cur = state.selGroup
      gsel.innerHTML = `<ui5-option value="all">全部分组</ui5-option>
        <ui5-option value="ungrouped" ?selected="${cur === 'ungrouped'}">未分组</ui5-option>
        ${state.groups.map((g) => `<ui5-option value="${esc(g.id)}" ?selected="${String(cur) === String(g.id)}">${esc(g.name || g.id)}${g.defCount != null ? ` (${g.defCount})` : ''}</ui5-option>`).join('')}`
      try { gsel.value = cur } catch {}
    }
    updateGrid(root)
    updateTree(root)
  }
}

function updateTree (root) {
  const box = root.querySelector('[data-apl-tree]')
  if (!box) return
  const tv = box.querySelector('[data-apl-tv]')
  if (tv) {
    // 组件树：仅重建数据集（保组件实例与滚动位置）
    const C = globalThis.__cmxDataComp || {}
    if (C.CmxDataSet && tv.__aplDs) {
      try { tv.__aplDs.setRows(orgTreeRows()) } catch { /* 数据集异常时整树重建 */ box.innerHTML = treeHtml(); bindTree(root) }
    }
    return
  }
  box.innerHTML = treeHtml()
  bindTree(root)
}

// ————————————————————— 页面结构 —————————————————————

function pageHtml () {
  return `
  <aside class="apl-card apl-side">
    <div class="apl-card-head">
      <ui5-icon name="tree" class="apl-head-ic"></ui5-icon>
      <div class="apl-card-title"><b>组织机构</b><small>子组织未配置时向上继承</small></div>
      <button class="flow-icon-btn" data-act="reload-orgs" title="刷新组织树">⟳</button>
    </div>
    <div class="apl-search"><ui5-icon name="search" class="apl-search-ic"></ui5-icon>
      <input class="flow-input" data-org-kw placeholder="过滤组织（名称 / 编码）" value="${esc(state.orgKw)}">
    </div>
    <div class="apl-tree" data-apl-tree>${treeHtml()}</div>
  </aside>
  <main class="apl-card apl-main">
    <div class="apl-card-head">
      <ui5-icon name="checkup-list" class="apl-head-ic"></ui5-icon>
      <div class="apl-card-title"><b>审批定义</b><small data-apl-sub>${state.selectedOrg ? esc(orgName(state.selectedOrg)) : '选择组织'} · 选择流程后点「审批定义」配置各节点审批对象</small></div>
      <span class="flow-sp"></span>
      <ui5-select class="apl-group-sel" data-apl-group title="按流程分组过滤">
        <ui5-option value="all">全部分组</ui5-option>
        <ui5-option value="ungrouped" ?selected="${state.selGroup === 'ungrouped'}">未分组</ui5-option>
        ${state.groups.map((g) => `<ui5-option value="${esc(g.id)}" ?selected="${String(state.selGroup) === String(g.id)}">${esc(g.name || g.id)}${g.defCount != null ? ` (${g.defCount})` : ''}</ui5-option>`).join('')}
      </ui5-select>
      <div class="apl-search"><ui5-icon name="search" class="apl-search-ic"></ui5-icon>
        <input class="flow-input" data-flow-kw placeholder="流程查询（编号 / 名称）" value="${esc(state.flowKw)}">
      </div>
      <button class="flow-btn slim" data-act="reload-flows">查 询</button>
    </div>
    <div class="apl-body">
      <div data-apl-flowerr></div>
      <cmx-revo-grid data-apl-grid class="apl-grid"></cmx-revo-grid>
      <div class="apl-foot"><cmx-pager data-apl-pager page-size="10" page-sizes="10,20,50"></cmx-pager></div>
    </div>
  </main>`
}

function treeHtml () {
  if (state.orgsErr) {
    return `<div class="apl-err-row"><span>组织树加载失败：${esc(state.orgsErr)}</span>
      <button class="apl-retry" data-act="reload-orgs">重试</button></div>`
  }
  if (!state.orgs.length) return `<div class="apl-hint">组织树加载中…</div>`
  const C = globalThis.__cmxDataComp || {}
  if (C.CmxDataSet && C.CmxColumnModel && customElements.get('cmx-web-treeview')) {
    return `<cmx-web-treeview data-apl-tv
        id-member="id" path-member="treePath" parent-path-member="treeParentPath"
        display-value-member="displayValue" has-children-member="hasChildren"
        expand-level="3" style="display:block;height:100%;"></cmx-web-treeview>`
  }
  // 降级：自绘缩进树
  return orgTreeRows().map((r) => `
    <button class="apl-org-node ${r.id === state.selectedOrg ? 'on' : ''}" data-org="${esc(r.id)}" style="padding-left:${10 + r.depth * 16}px" title="${esc(r.displayValue)}">
      <span class="apl-org-dot"></span><span class="apl-org-name">${esc(r.name)}</span>${r.code ? `<small>${esc(r.code)}</small>` : ''}
    </button>`).join('')
}

/** 组织扁平行 → 树行（含过滤：命中行 + 祖先链全保留；treePath 沿物化路径）。 */
function orgTreeRows () {
  const kw = state.orgKw.trim().toLowerCase()
  let list = state.orgs
  if (kw) {
    const hit = new Set()
    const byId = new Map(state.orgs.map((o) => [o.id, o]))
    for (const o of state.orgs) {
      const hay = `${o.name || ''} ${o.code || ''} ${o.id}`.toLowerCase()
      if (hay.includes(kw)) {
        let cur = o
        while (cur) { hit.add(cur.id); const pid = cur.parentId; cur = pid ? byId.get(pid) : null }
      }
    }
    list = state.orgs.filter((o) => hit.has(o.id))
  }
  return [...list].sort((a, b) => String(a.path || a.id).localeCompare(String(b.path || b.id)))
    .map((o) => {
      const segs = String(o.path || o.id).split('/').filter(Boolean)
      const parentSegs = segs.slice(0, -1)
      return {
        id: o.id, code: o.code || '', name: o.name || o.id,
        depth: Math.max(0, segs.length - 1),
        displayValue: o.name ? `${o.name} (${o.code || o.id})` : o.id,
        hasChildren: state.orgs.some((x) => x.parentId === o.id),
        treePath: '/' + segs.join('/'),
        treeParentPath: parentSegs.length ? '/' + parentSegs.join('/') : '',
      }
    })
}

// ————————————————————— 流程表格（cmx-revo-grid + cmx-pager，后端分页） —————————————————————

/** 列模型一次构建（grid.__aplCols 标志）；状态 tag 用 cellTemplate（非按钮的自定义单元格）。 */
function buildColumnModel () {
  const C = globalThis.__cmxDataComp || {}
  const tagCell = (h, props) => {
    const ok = !!(props.model && props.model.anyCfg)
    const fg = ok ? 'var(--neo-mint,var(--sapPositiveColor,#10b981))' : 'var(--neo-warn,var(--sapCriticalColor,#f59e0b))'
    return h('span', { style: { display: 'inline-flex', alignItems: 'center', height: '18px', padding: '0 8px', borderRadius: '9px', fontSize: '10.5px', fontWeight: '700', whiteSpace: 'nowrap', background: `color-mix(in srgb, ${fg} 16%, var(--sapList_Background,#fff))`, color: fg, border: `1px solid color-mix(in srgb, ${fg} 42%, transparent)`, fontFamily: 'ui-monospace,Menlo,monospace', letterSpacing: '.02em' } }, ok ? '已有组织配置' : '未配置')
  }
  const nameCell = (h, props) => {
    const m = props.model || {}
    const kids = [h('span', { style: { overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' } }, String(m.name || ''))]
    // 草稿流程：名称旁挂橙 tag（发布后 tag 消失）
    if (String(m.state || '').toUpperCase() !== 'PUBLISHED') {
      const label = String(m.state || '').toUpperCase() === 'DRAFT' ? '草稿' : String(m.state || '')
      kids.push(h('span', { style: { flex: '0 0 auto', display: 'inline-flex', alignItems: 'center', height: '16px', padding: '0 6px', borderRadius: '8px', fontSize: '9.5px', fontWeight: '700', background: 'color-mix(in srgb, var(--neo-warn,#f59e0b) 16%, var(--sapList_Background,#fff))', color: 'var(--neo-warn,#f59e0b)', border: '1px solid color-mix(in srgb, var(--neo-warn,#f59e0b) 42%, transparent)' } }, label))
    }
    return h('span', { style: { display: 'flex', alignItems: 'center', gap: '6px', width: '100%', minWidth: '0' } }, kids)
  }
  return new C.CmxColumnModel({ members: [
    new C.CmxColumn({ id: 'key', caption: '流程编号', dataType: 'VARCHAR', width: '170px', edit: { mode: 'readonly' } }),
    new C.CmxColumn({ id: 'name', caption: '流程名称', dataType: 'VARCHAR', edit: { mode: 'readonly' }, cellTemplate: nameCell }),
    new C.CmxColumn({ id: 'versionText', caption: '版本', dataType: 'VARCHAR', width: '76px', edit: { mode: 'readonly' } }),
    new C.CmxColumn({ id: 'nodeCount', caption: '审批节点', dataType: 'VARCHAR', width: '84px', edit: { mode: 'readonly' } }),
    new C.CmxColumn({ id: 'cfgText', caption: '审批配置', dataType: 'VARCHAR', width: '116px', edit: { mode: 'readonly' }, cellTemplate: tagCell }),
    new C.CmxColumn({ id: '_action', caption: '操作', dataType: 'VARCHAR', width: '120px', frozen: 'right',
      edit: { mode: 'readonly' },
      display: { mode: 'actions', actions: [
        { text: '审批定义', actionRef: 'open', icon: 'edit', variant: 'emphasized' },
      ] } }),
  ] })
}

/** 当前页行（后端已分页，前端不再切片）。 */
function gridRows () {
  return state.flows.map((f) => ({
    id: f.key,
    key: f.key,
    name: f.name || f.key,
    state: f.state || '',
    versionText: f.version ? `v${f.version}` : '—',
    nodeCount: String((f.approvalNodes || []).length),
    cfgText: f.anyOrgConfigured ? '已有组织配置' : '未配置',
    anyCfg: !!f.anyOrgConfigured,
  }))
}

function updateGrid (root) {
  const grid = root.querySelector('[data-apl-grid]')
  if (!grid) return
  const C = globalThis.__cmxDataComp || {}
  if (!C.CmxColumnModel || !C.CmxDataSet || !customElements.get('cmx-revo-grid')) return
  // 过滤变化后页码可能越界（后端返回空页且总数还在）：回退一页重拉
  if (!state.flows.length && state.page > 1 && state.total > 0) {
    state.page = Math.max(1, Math.ceil(state.total / state.pageSize))
    loadFlows()
    return
  }
  if (!grid.__aplCols) {
    grid.setColumnModel(buildColumnModel())
    // showRowIndex：组件自带序号列（替代手写 _idx）；showTotals 关（列表无合计意义）
    grid.setOptions({ fillHeight: true, stretch: true, alternateRowColor: true, showRequiredMark: false, cellTooltip: true, editable: false, showRowIndex: true, showTotals: false })
    grid.__aplCols = true
  }
  const ds = new C.CmxDataSet({})
  ds.setRows(gridRows())
  grid.setDataSet(ds)
  try { grid.refreshLayout?.() } catch {}
  const pager = root.querySelector('[data-apl-pager]')
  if (pager) { try { pager.total = state.total } catch {} }
}

function bindGrid (root) {
  const grid = root.querySelector('[data-apl-grid]')
  if (!grid || grid.__aplBound) return
  grid.__aplBound = true
  // 操作列「审批定义」：rowId 是 revo-grid 行索引，须经 _ds.rows 反查业务行
  grid.addEventListener('cmx-cell-link-click', (e) => {
    const { rowId, actionRef } = (e && e.detail) || {}
    if (actionRef !== 'open') return
    const ds = grid._ds
    const row = ds && ds.rows ? ds.rows[parseInt(rowId, 10)] : null
    const real = row && row.toPlainObject ? row.toPlainObject() : row
    if (real && real.key) openConfig(real.key)
  })
  const pager = root.querySelector('[data-apl-pager]')
  if (pager && !pager.__aplBound) {
    pager.__aplBound = true
    pager.addEventListener('page-change', (e) => {
      const d = (e && e.detail) || {}
      state.page = d.page || 1
      state.pageSize = d.pageSize || state.pageSize
      loadFlows() // 后端分页：页码变化重拉
    })
  }
}

// ————————————————————— 数据加载 —————————————————————

async function loadOrgs () {
  try {
    const d = await apiPost('/approval-defs/orgs')
    state.orgs = (d && d.orgs) || []
    state.orgsErr = ''
    if (!state.selectedOrg && state.orgs.length) {
      const root = [...state.orgs].sort((a, b) => String(a.path || '').length - String(b.path || '').length)[0]
      state.selectedOrg = root ? root.id : null
    }
  } catch (e) {
    state.orgsErr = e.message || String(e)
  }
  refreshAll()
}

/** 流程分组列表（/definition-groups，definition-manager 同源）——供分组过滤下拉。 */
async function loadGroups () {
  try {
    const d = await apiPost('/definition-groups', {})
    state.groups = (d && d.rows) || []
  } catch { state.groups = [] }
  refreshAll()
}

/** 后端分页拉取：/approval-defs/flows {keyword?, groupId?/ungrouped?, page, pageSize}。 */
async function loadFlows () {
  try {
    const body = { page: state.page, pageSize: state.pageSize }
    const kw = state.flowKw.trim()
    if (kw) body.keyword = kw
    if (state.selGroup === 'ungrouped') body.ungrouped = true
    else if (state.selGroup !== 'all') body.groupId = Number(state.selGroup)
    const d = await apiPost('/approval-defs/flows', body)
    state.flows = (d && d.flows) || []
    state.total = (d && d.total) || 0
    state.flowsErr = ''
  } catch (e) {
    state.flowsErr = e.message || String(e)
  }
  refreshAll()
}

function orgName (id) {
  const o = state.orgs.find((x) => x.id === id)
  if (!o) return id || '（未知组织）'
  return o.name ? `${o.name}(${o.code || o.id})` : (o.code || o.id)
}

// ————————————————————— 打开配置页（并列门户标签页） —————————————————————

/** 点「审批定义」→ openNode 打开独立配置页（portal.flow.approval-def-config）。
 *  同一 (组织 × 流程) 复用同一 tab（id 去重），不同组合多开。 */
function openConfig (defKey) {
  const orgId = state.selectedOrg
  if (!orgId) { toast('请先在左侧选择组织'); return }
  const f = state.flows.find((x) => x.key === defKey)
  let app = null
  try { app = document.querySelector('cmx-portal-app') } catch { app = null }
  if (!app || typeof app.openNode !== 'function') {
    // 宿主探测兜底（native 页在 shadow 树内，逐层向上找 openNode）
    let n = state.hosts.values().next().value
    for (let i = 0; i < 8 && n; i++) {
      if (typeof n.openNode === 'function') { app = n; break }
      const r = n.getRootNode && n.getRootNode(); n = r && r.host
    }
  }
  if (!app || typeof app.openNode !== 'function') { toast('未找到门户页签容器，无法打开配置页'); return }
  const caption = `审批定义 · ${f && f.name ? f.name : defKey}`
  const key = `${orgId}--${defKey}`.replace(/[^A-Za-z0-9_-]+/g, '_')
  try {
    app.openNode({
      id: `portal.flow.approval-def-config-${key}`, name: 'approval-def-config', caption, type: 'workspace-node',
      domain_code: state.dam.domain || undefined, application_code: state.dam.application || undefined,
      workspace: { content: { caption, views: [{ type: 'native_pages', native_page: 'portal.flow.approval-def-config', view: 'content' }] } },
    }, { initialContext: { orgId, defKey } })
  } catch (e) { toast('打开配置页失败: ' + e.message); return }
  // 已开的配置页不会因 openNode 复用而重载：广播带参，让目标页自行刷新上下文
  try { window.dispatchEvent(new CustomEvent('cmx-apw-open', { detail: { orgId, defKey } })) } catch {}
}

// ————————————————————— 事件绑定 —————————————————————

function bind (root) {
  const okw = root.querySelector('[data-org-kw]')
  if (okw) okw.addEventListener('input', () => { state.orgKw = okw.value; updateTree(root) })
  // 分组过滤下拉（change 即查；重置回第 1 页）
  const gsel = root.querySelector('[data-apl-group]')
  if (gsel && !gsel.__aplBound) {
    gsel.__aplBound = true
    gsel.addEventListener('change', () => {
      state.selGroup = gsel.value || 'all'
      state.page = 1
      loadFlows()
    })
  }
  const fkw = root.querySelector('[data-flow-kw]')
  if (fkw) {
    fkw.addEventListener('input', debounce(() => { state.flowKw = fkw.value; state.page = 1; loadFlows() }, 300))
    fkw.addEventListener('keydown', (e) => { if (e.key === 'Enter') { state.flowKw = fkw.value; state.page = 1; loadFlows() } })
  }
  root.addEventListener('click', (e) => {
    const orgBtn = e.target.closest('[data-org]')
    if (orgBtn) { state.selectedOrg = orgBtn.getAttribute('data-org'); refreshAll(); return }
    if (e.target.closest('[data-act="reload-orgs"]')) { loadOrgs(); return }
    if (e.target.closest('[data-act="reload-flows"]')) { state.page = 1; loadFlows() }
  })
}

function bindTree (root) {
  const tv = root.querySelector('[data-apl-tv]')
  if (!tv) return
  const C = globalThis.__cmxDataComp || {}
  if (tv.__apwBound) { try { tv.refresh?.() } catch {} return }
  try {
    if (!tv.__aplDs && C.CmxDataSet) {
      const ds = new C.CmxDataSet({})
      ds.setRows(orgTreeRows())
      tv.__aplDs = ds
      tv.setDataSet(ds)
    }
    if (C.CmxColumnModel && tv.setColumnModel) {
      const col = new C.CmxColumnModel({ members: [], titleColIds: ['displayValue'], iconCol: '' })
      try { tv.setColumnModel(col) } catch { /* 列模型可选 */ }
    }
    tv.__apwBound = true
    tv.addEventListener('node-clicked', (e) => {
      const node = e && e.detail && e.detail.node
      const id = node && (node.id != null ? node.id : (node.data && node.data.id))
      if (id != null) selectOrg(String(id))
    })
    // 兜底：内层 keenmate 树的 node-clicked 在部分环境不派发，composed click 穿 shadow 后
    // 从命中行的 data-tree-path 解析（末段即组织 id）。
    tv.addEventListener('click', (e) => {
      const path = (e.composedPath && e.composedPath()) || []
      const row = path.find((x) => x && x.getAttribute && x.getAttribute('data-tree-path'))
      const treePath = row ? row.getAttribute('data-tree-path') : ''
      const id = treePath ? treePath.split('/').filter(Boolean).pop() : null
      if (id) selectOrg(id)
    })
  } catch { /* 绑定失败保留空树区 */ }
}

function selectOrg (id) {
  if (state.selectedOrg === id) return
  state.selectedOrg = id
  refreshAll()
}

function debounce (fn, ms) {
  let t = null
  return (...args) => { clearTimeout(t); t = setTimeout(() => fn(...args), ms) }
}

// 配置页保存/删除后广播 → 本页刷新「审批配置」列
try { window.removeEventListener('cmx-approval-defs-changed', __onDefsChanged) } catch {}
function __onDefsChanged () { loadFlows() }
try { window.addEventListener('cmx-approval-defs-changed', __onDefsChanged) } catch {}

// ————————————————————— 样式（令牌层派生，零硬编码） —————————————————————

function styleCss () {
  return `
  /* 设计令牌层：页面骨架接 Neo 视觉语言——色值一律 var(--neo-*) 优先 + var(--sap*) 派生
     （light/dark 自动翻，写死值仅 fallback），强调色挂 --neo-accent 跟随门户 Neo 强调色。
     表格/分页/树为 cmx 组件自带 Neo 皮肤；注释内不出现星号斜杠序列。 */
  .apl{
    --accent:var(--neo-accent,var(--neo-cyan,#00b4d8));
    --accent-2:var(--neo-accent-2,var(--neo-violet,#7c3aed));
    --accent-ink:var(--sapButton_Emphasized_TextColor,#fff);
    --ink:var(--sapTextColor,#1d2d3e);
    --muted:var(--sapContent_LabelColor,#6a6d70);
    --line:var(--neo-border,color-mix(in srgb,var(--neo-accent,#00b4d8) 26%,var(--sapGroup_ContentBorderColor,#d9d9d9)));
    --line-soft:var(--neo-border-subtle,color-mix(in srgb,var(--neo-accent,#00b4d8) 12%,var(--sapGroup_TitleBorderColor,#e9e9e9)));
    --surface:var(--sapBackgroundColor,var(--sapList_Background,#f7f7f7));
    --tile:var(--sapList_Background,#fff);
    --header:var(--sapList_HeaderBackground,var(--sapTile_Background,#fbfdff));
    --glass:var(--neo-glass,color-mix(in srgb,var(--tile) 88%,transparent));
    --ok:var(--neo-mint,var(--sapPositiveColor,#10b981));
    --warn:var(--neo-warn,var(--sapCriticalColor,#f59e0b));
    --red:var(--sapNegativeColor,#cf222e);
    --red-soft:color-mix(in srgb,var(--red) 14%,var(--tile));
    --accent-soft:color-mix(in srgb,var(--accent) 13%,var(--tile));
    --hover:color-mix(in srgb,var(--accent) 8%,transparent);
    --glow:var(--neo-glow,color-mix(in srgb,var(--accent) 20%,transparent));
    height:100%;display:flex;gap:12px;padding:12px;box-sizing:border-box;
    font:13px/1.5 var(--sapFontFamily,system-ui,sans-serif);color:var(--ink);background:var(--surface)}
  .apl *{box-sizing:border-box}
  .apl ui5-icon{color:currentColor}
  .flow-sp{flex:1}
  .mono{font-family:ui-monospace,Menlo,monospace;font-size:.92em}
  /* 卡片骨架：Neo 边框 + 荧光微光 + 圆角 */
  .apl-card{background:var(--tile);border:1px solid var(--line);border-radius:10px;box-shadow:0 1px 8px color-mix(in srgb,var(--ink) 5%,transparent),0 0 14px color-mix(in srgb,var(--accent) 5%,transparent);display:flex;flex-direction:column;overflow:hidden;min-height:0}
  .apl-side{flex:0 0 292px}
  .apl-main{flex:1;min-width:0}
  /* 卡片头：accent 渐变高光 + 底部 accent→accent-2 渐变细线（Neo 高光条特征） */
  .apl-card-head{position:relative;flex:0 0 auto;display:flex;align-items:center;gap:10px;padding:13px 16px 12px;border-bottom:1px solid var(--line-soft);background:linear-gradient(90deg,color-mix(in srgb,var(--accent) 10%,var(--header)),var(--header) 62%)}
  .apl-card-head::after{content:"";position:absolute;left:0;right:0;bottom:-1px;height:1px;background:linear-gradient(90deg,var(--accent),color-mix(in srgb,var(--accent-2) 55%,transparent) 42%,transparent 82%)}
  .apl-head-ic{width:18px;height:18px;color:var(--accent);filter:drop-shadow(0 0 5px var(--glow));flex:0 0 auto}
  .apl-card-title{min-width:0;flex:1}
  .apl-card-title b{display:block;font-size:14px;letter-spacing:.02em}
  .apl-card-title small{display:block;font-size:11.5px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  /* 搜索框（胶囊）：玻璃底 + accent 聚焦 */
  .apl-search{position:relative;display:flex;align-items:center}
  .apl-search .flow-input{padding-left:26px;border-radius:9px;background:var(--glass)}
  .apl-search-ic{position:absolute;left:8px;width:13px;height:13px;color:var(--muted);pointer-events:none;z-index:1}
  .flow-input{font:inherit;font-size:12.5px;border:1px solid var(--line);border-radius:9px;padding:0 10px;background:var(--tile);color:var(--ink);height:30px;min-width:0;transition:border-color .13s,box-shadow .13s}
  .apl-main .apl-search .flow-input{width:230px}
  .apl-group-sel{width:172px;flex:0 0 auto}
  .flow-input:focus{outline:none;border-color:var(--accent);box-shadow:0 0 0 3px var(--glow)}
  /* 按钮：accent hover / 强调填充 + 荧光 */
  .flow-btn{font:inherit;font-size:12.5px;border:1px solid var(--line);background:var(--tile);color:var(--ink);border-radius:9px;padding:6px 12px;cursor:pointer;font-weight:600;transition:all .13s;display:inline-flex;align-items:center;gap:5px;white-space:nowrap}
  .flow-btn:hover{border-color:var(--accent);color:var(--accent);background:var(--accent-soft);box-shadow:0 1px 8px var(--glow)}
  .flow-btn.slim{padding:4px 11px;font-size:11.5px;height:26px}
  .flow-icon-btn{border:1px solid var(--line);background:var(--tile);color:var(--muted);border-radius:8px;width:28px;height:28px;cursor:pointer;display:grid;place-items:center;transition:all .13s;flex:0 0 auto}
  .flow-icon-btn:hover{color:var(--accent);border-color:var(--accent);background:var(--accent-soft)}
  /* 组织树：accent 选中条 + 荧光圆点 */
  .apl-tree{flex:1;overflow:auto;padding:8px;background:var(--glass)}
  .apl-org-node{display:flex;align-items:center;gap:7px;width:100%;border:0;background:transparent;cursor:pointer;padding:6px 8px;font:inherit;font-size:12.5px;color:var(--ink);text-align:left;border-left:2px solid transparent;border-radius:0 8px 8px 0;transition:background .12s}
  .apl-org-node:hover{background:var(--hover)}
  .apl-org-node.on{background:var(--accent-soft);border-left-color:var(--accent);font-weight:600}
  .apl-org-dot{width:7px;height:7px;border-radius:50%;background:color-mix(in srgb,var(--accent) 45%,var(--line-soft));flex:0 0 auto}
  .apl-org-node.on .apl-org-dot{background:var(--accent);box-shadow:0 0 6px var(--glow)}
  .apl-org-name{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .apl-org-node small{color:var(--muted);font-family:ui-monospace,Menlo,monospace;font-size:10px}
  /* 表格区（revo-grid 撑满 + 底部分页栏） */
  .apl-body{flex:1;display:flex;flex-direction:column;min-height:0}
  .apl-grid{flex:1 1 auto;min-height:0;width:100%}
  .apl-foot{flex:0 0 auto;display:flex;justify-content:flex-end;align-items:center;padding:5px 12px;border-top:1px solid var(--line-soft);background:var(--header)}
  /* 空态 / 错误行（就地重试） */
  .apl-empty{height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:6px;color:var(--muted);padding:40px 20px;text-align:center}
  .apl-empty b{font-size:13.5px;color:var(--ink)}
  .apl-empty small{font-size:12px}
  .apl-hint{padding:14px;font-size:12px;color:var(--muted)}
  .apl-err-row{display:flex;align-items:center;gap:8px;flex-wrap:wrap;margin:12px;padding:10px 12px;border:1px solid color-mix(in srgb,var(--red) 38%,var(--line));background:var(--red-soft);border-radius:9px;font-size:12px;color:var(--ink)}
  .apl-err-row span{flex:1;min-width:120px}
  .apl-retry{font:inherit;font-size:11.5px;font-weight:700;border:1px solid color-mix(in srgb,var(--red) 42%,var(--line));background:var(--tile);color:var(--red);border-radius:8px;padding:4px 11px;cursor:pointer;transition:all .13s}
  .apl-retry:hover{background:var(--red-soft)}
  `
}

// ————————————————————— 门户壳 export default —————————————————————
// 单 content view（树 + 组件表格同页）；configure 组件壳契约同其余 flow 页；__state 仅供调试/自动化。
export { configure, state as __state }
export default {
  defaultView: 'content',
  views: {
    async content (ctx) { return mount(ctx, 'content') },
  },
}
