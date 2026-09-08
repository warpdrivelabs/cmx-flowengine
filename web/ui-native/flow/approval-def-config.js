/**
 * approval-def-config —— 审批定义配置页（native_pages，两级入口的第二级，由列表页动态打开）。
 *
 * 打开方式：列表页（portal.flow.approval-def-list）行内「审批定义」→ cmx-portal-app.openNode
 * 并列门户标签页 + initialContext {orgId, defKey}；不进菜单。
 *
 * 布局（对齐经典审批定义配置页）：顶栏（返回｜组织机构 + 流程名称 + 版本/未保存｜覆盖面/修改记录/
 * 删除｜悬空对账/保存）+ 左 bpmn-js 只读画布（点击节点选中）+ 右侧「基本属性 / 审批对象」面板。
 *
 * 画布：流程 XML 无 DI 图形段时按流程结构**自动分层布局**注入 BPMNDiagram 后装载（不再降级清单、
 * 不黑屏），画布左上角挂「自动布局」角标说明。
 *
 * 数据契约（serde camelCase + SCREAMING_SNAKE_CASE，与 cmx-flow-model::approval 严格对齐）：
 *   NodeApproval = { inherit(缺省 true=继承上级), mode: SINGLE|ANY|PARALLEL_COUNTERSIGN|
 *     SEQUENTIAL_COUNTERSIGN, objects: [{kind, value}], assignWay: NONE(P0), collectionVar?,
 *     elementVar?, completionCondition?, emptyPolicy: INCIDENT|AUTO_PASS|ASSIGN, fallbackAssignee?,
 *     selfApproval: NORMAL|AUTO_PASS, form?, cc: [] }
 *   保存 POST /approval-defs/save {defKey, orgId, content:{nodes}, note?} —— 整体新版本+激活；
 *   保存/删除成功广播 window 事件 cmx-approval-defs-changed（列表页刷新配置列）。
 *
 * 主题：UI5 大主题 + Neo 皮肤双合规零硬编码；画布暗色用 data-theme 布尔覆盖（bpmn-js SVG 不吃 --sap*）。
 */

const CFG = {
  apiBase: '',
  fetchInit: { credentials: 'same-origin' },
  authHeaders: () => ({}),
  bpmnBase: '',
  getUser: () => { try { return window.localStorage.getItem('cmx_user_id') || window.localStorage.getItem('cmx_username') || 'admin' } catch { return 'admin' } },
}
function configure (o) { Object.assign(CFG, o || {}); return CFG }
function currentUser () { try { return CFG.getUser() || 'admin' } catch { return 'admin' } }

function bpmnBase () {
  if (CFG.bpmnBase) return CFG.bpmnBase
  return location.pathname.startsWith('/portal/') ? '/portal/vendor/bpmn-js' : '/vendor/bpmn-js'
}

const state = {
  hosts: new Set(),
  orgId: null,         // 生效组织 id（initialContext.orgId）
  defKey: null,        // 流程 def_key（initialContext.defKey）
  loaded: false,       // 上下文（org×flow）是否已加载
  _booting: false,     // 多宿主并发 mount 的加载锁
  orgs: [],            // 组织目录（orgName 显示 + ORG 对象下拉）
  orgsErr: '',
  bpmnName: '',
  bpmnXml: '',         // ensureDiagramXml 处理后的 XML（自动布局已注入）
  autoLayout: false,   // 源 XML 无 DI、画布为自动生成布局
  modeler: null,
  canvasEl: null,
  dark: false,
  coverage: null,      // {nodes:[{nodeBpmnId,nodeName,resolved,resolvedFromOrg,mode}]}
  localNodes: {},      // 本组织文档编辑副本 {bpmnId: NodeApproval}
  activeVersion: null,
  selId: null,         // 选中节点 bpmn id
  parentCfg: null,     // 选中节点「上级生效配置」只读快照
  saveDlg: null,       // 保存确认（__delete 复用为删除确认）
  verDlg: null,        // 修改记录
  dangDlg: null,       // 悬空对账
  leaveDlg: false,     // 未保存离开确认
  note: '',
  dirty: false,
  busy: false,
  idn: { users: [], roles: [], positions: [], loaded: false, mode: null },
}

const { escHtml: esc } = globalThis.__cmxDataComp
const { apiJson: _sharedApiJson } = globalThis.__cmxDataComp
const { showCmxToast: toast } = globalThis.__cmxDataComp
const __CMX_DT = (typeof globalThis !== 'undefined' && globalThis.cmx && globalThis.cmx.datetime) || null
const fmtT = (t) => (__CMX_DT ? __CMX_DT.fmtDateTime(t) : (t ? String(t) : ''))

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
  if (host) { host.__apwView = view; host.__apcState = state } // __apcState 供调试/自动化透视，勿依赖
  const render = () => {
    const root = hostRoot(host)
    if (!root || !root.isConnected) return
    root.innerHTML = `<style>${styleCss()}</style><div class="apc" data-theme="light">${pageHtml()}</div>`
    bindChrome(root)
    bindProperty(root)
    applyCanvasTheme(root)
  }
  // 用 setTimeout 而非 requestAnimationFrame：门户 webview 渲染管线挂起时 rAF 永不触发，
  // 页面会停在「同步骨架、无绑定无数据」的假死态；宏任务不受渲染帧节流。
  setTimeout(async () => {
    render()
    try { window.addEventListener('cmx-apw-open', __onReopen) } catch {}
    // 门户切主题：chrome 令牌自动翻，画布 data-theme 需手动翻（bpmn-js SVG 不吃 --sap*）
    try { window.addEventListener('cmx-portal-theme-change', __onThemeChange) } catch {}
    // initialContext（orgId/defKey）：幂等读取——门户为同一模块创建多个宿主实例（多 tab-pane 副本），
    // 不能用「只消费一次」标记（首个宿主可能拿不到 context 导致后续不再重试）；
    // 拿到且与当前不同（或尚未加载）才重载，_booting 防多宿主并发重复加载。
    try {
      const wctx = host && host.workspace && host.workspace.context
      const get = (k) => (wctx && typeof wctx.get === 'function' ? wctx.get(k) : undefined)
      const oid = get('orgId') || null
      const dk = get('defKey') || get('definitionKey') || null
      if (oid && dk) {
        if (state._booting) return
        if (oid !== state.orgId || dk !== state.defKey || !state.loaded) {
          state._booting = true
          state.orgId = oid
          state.defKey = dk
          state.dirty = false
          state.selId = null
          state.parentCfg = null
          state.activeVersion = null
          state.coverage = null
          state.localNodes = {}
          state.autoLayout = false
          state.bpmnXml = ''
          state.saveDlg = null
          state.verDlg = null
          state.dangDlg = null
          try {
            // 首次拿到上下文：空态整页重建为正式布局（顶栏/画布/右栏），再拉数据
            remountAll(host)
            await loadOrgs()
            loadIdn()
            await loadContext()
            state.loaded = true
          } finally { state._booting = false }
        }
      } else {
        refreshChrome()
      }
    } catch { refreshChrome() }
  })
  return `<style>${styleCss()}</style><div class="apc" data-theme="light">${pageHtml()}</div>`
}

/** 门户切主题 → 翻各宿主画布 data-theme（不重渲染画布 DOM）。 */
function __onThemeChange () {
  for (const host of Array.from(state.hosts)) {
    if (!host || !host.isConnected) continue
    const root = hostRoot(host)
    if (root) applyCanvasTheme(root)
  }
}

/** 已开的配置页被列表页再次聚焦（同 id 复用）：context 换了组织/流程时原地重载。 */async function __onReopen (e) {
  const d = (e && e.detail) || {}
  if (!d.orgId || !d.defKey) return
  if (d.orgId === state.orgId && d.defKey === state.defKey) return
  state.orgId = d.orgId
  state.defKey = d.defKey
  state.dirty = false
  state.selId = null
  state.parentCfg = null
  state.activeVersion = null
  state.coverage = null
  state.localNodes = {}
  state.autoLayout = false
  state.bpmnXml = ''
  state.bpmnName = ''
  state.saveDlg = null
  state.verDlg = null
  state.dangDlg = null
  if (!state.orgs.length) await loadOrgs()
  await loadContext()
}

function refreshChrome () {
  for (const host of Array.from(state.hosts)) {
    if (!host || !host.isConnected || host.__apwView !== 'content') continue
    const root = hostRoot(host)
    if (!root) continue
    const tb = root.querySelector('[data-apc-top]')
    if (tb) tb.innerHTML = topbarHtml()
    const prop = root.querySelector('[data-apc-prop]')
    if (prop) prop.innerHTML = propertyHtml()
    const dlg = root.querySelector('[data-apc-dlg]')
    if (dlg) dlg.innerHTML = `${saveDialogHtml()}${verDialogHtml()}${dangDialogHtml()}${leaveDialogHtml()}`
    bindChrome(root)
    bindProperty(root)
  }
}
const refreshProperty = refreshChrome
const refreshDialogs = refreshChrome
const refreshTopbar = refreshChrome

function applyCanvasTheme (root) {
  if (!root || !root.querySelector) return
  state.dark = detectDarkMode()
  const apc = root.querySelector('.apc')
  if (apc) apc.setAttribute('data-theme', state.dark ? 'dark' : 'light')
}

function detectDarkMode () {
  if (typeof getComputedStyle === 'undefined') return false
  try {
    const bg = getComputedStyle(document.documentElement).getPropertyValue('--sapBackgroundColor').trim()
    if (bg) {
      let r, g, b
      const hex = bg.match(/^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})/i)
      if (hex) { r = parseInt(hex[1], 16); g = parseInt(hex[2], 16); b = parseInt(hex[3], 16) }
      else {
        const rgb = bg.match(/rgba?\((\d+)[,\s]+(\d+)[,\s]+(\d+)/)
        if (rgb) { r = +rgb[1]; g = +rgb[2]; b = +rgb[3] }
      }
      if (r != null) return (0.299 * r + 0.587 * g + 0.114 * b) < 128
    }
  } catch (_) {}
  try { return window.matchMedia('(prefers-color-scheme: dark)').matches } catch { return false }
}

// ————————————————————— 枚举与文案 —————————————————————

const MODE_LABEL = {
  SINGLE: '单签',
  ANY: '或签',
  PARALLEL_COUNTERSIGN: '并行会签',
  SEQUENTIAL_COUNTERSIGN: '串行会签',
}
const MODES = [
  { v: 'SINGLE', label: '单签', hint: '单任务，办结即过' },
  { v: 'ANY', label: '或签', hint: '并发派发，一人通过即整体通过' },
  { v: 'PARALLEL_COUNTERSIGN', label: '并行会签', hint: '齐头并进，全员完成收口' },
  { v: 'SEQUENTIAL_COUNTERSIGN', label: '串行会签', hint: '逐个办理（顺序）' },
]
const KIND_LABEL = {
  USER: '指定用户',
  ROLE: '角色',
  POSITION: '岗位',
  ORG: '部门',
  ORG_LEADER: '部门领导',
  INITIATOR: '发起人',
  INITIATOR_LEADER: '发起人上级',
}
const KINDS = ['USER', 'ROLE', 'POSITION', 'ORG', 'ORG_LEADER', 'INITIATOR', 'INITIATOR_LEADER']
const EMPTY_LABEL = { INCIDENT: '落异常（Incident）', AUTO_PASS: '自动通过（留痕）', ASSIGN: '转指定人' }
const EMPTYS = [
  { v: 'INCIDENT', label: '落异常', hint: '令牌停故障态，运维可见，改配置后重试恢复（缺省）' },
  { v: 'AUTO_PASS', label: '自动通过', hint: '建 system 已办结任务留痕，流程继续' },
  { v: 'ASSIGN', label: '转指定人', hint: '直派兜底人；兜底无效仍落异常' },
]
const SELF_LABEL = { NORMAL: '照常审批', AUTO_PASS: '自动通过' }
const SELFS = [
  { v: 'NORMAL', label: '照常审批', hint: '发起人也在审批链里就正常审批（缺省）' },
  { v: 'AUTO_PASS', label: '自动通过', hint: '仅单签通道且解析恰为发起人一人时生效（防死循环特例，须显式勾选）' },
]

/** 未显式配置节点的展示缺省——与后端 Default 对齐：inherit=true（继承上级，沿组织树向上解析）。 */
function emptyNodeCfg () {
  return {
    inherit: true,
    mode: 'SINGLE',
    objects: [],
    assignWay: 'NONE',
    emptyPolicy: 'INCIDENT',
    selfApproval: 'NORMAL',
    cc: [],
  }
}
/** inherit=true 的文档项只保留开关（其余字段不提交，serde 缺省兜底，diff 干净）。 */
function normalizeForSave (cfg) {
  if (!cfg || cfg.inherit) return { inherit: true }
  const out = {
    inherit: false,
    mode: cfg.mode || 'SINGLE',
    objects: (cfg.objects || []).map((o) => ({ kind: o.kind, value: String(o.value || '') })),
    assignWay: 'NONE',
    emptyPolicy: cfg.emptyPolicy || 'INCIDENT',
    selfApproval: cfg.selfApproval || 'NORMAL',
    cc: (cfg.cc || []).map((o) => ({ kind: o.kind, value: String(o.value || '') })),
  }
  if (cfg.collectionVar) out.collectionVar = String(cfg.collectionVar)
  if (cfg.elementVar) out.elementVar = String(cfg.elementVar)
  if (cfg.completionCondition) out.completionCondition = String(cfg.completionCondition)
  if (out.emptyPolicy === 'ASSIGN' && cfg.fallbackAssignee) out.fallbackAssignee = String(cfg.fallbackAssignee)
  if (cfg.form && (cfg.form.formKey || cfg.form.formMode || (cfg.form.formFields || []).length)) {
    out.form = {
      formFields: (cfg.form.formFields || []).map((s) => String(s)).filter(Boolean),
    }
    if (cfg.form.formKey) out.form.formKey = String(cfg.form.formKey)
    if (cfg.form.formMode) out.form.formMode = String(cfg.form.formMode)
  }
  return out
}
/** 节点配置的一行人读摘要（coverage 清单 / diff / 继承块通用）。 */
function cfgSummary (cfg) {
  if (!cfg) return '未配置'
  if (cfg.inherit) return '继承上级'
  const bits = []
  bits.push(MODE_LABEL[cfg.mode] || cfg.mode || '单签')
  const objs = cfg.objects || []
  if (objs.length) {
    const byKind = {}
    for (const o of objs) { (byKind[o.kind] = byKind[o.kind] || []).push(o.value || '·') }
    bits.push(KINDS.filter((k) => byKind[k]).map((k) => `${KIND_LABEL[k]}(${byKind[k].length})`).join(' '))
  } else if (cfg.collectionVar) {
    bits.push(`元素集合 ${cfg.collectionVar}`)
  } else {
    bits.push('未配对象')
  }
  if (cfg.emptyPolicy && cfg.emptyPolicy !== 'INCIDENT') bits.push(EMPTY_LABEL[cfg.emptyPolicy] || cfg.emptyPolicy)
  if (cfg.selfApproval === 'AUTO_PASS') bits.push('发起人自动通过')
  if (cfg.completionCondition) bits.push('自定义完成条件')
  return bits.join(' · ')
}
function orgName (id) {
  const o = state.orgs.find((x) => x.id === id)
  if (!o) return id || '（未知组织）'
  return o.name ? `${o.name}(${o.code || o.id})` : (o.code || o.id)
}

// ————————————————————— 数据加载 —————————————————————

async function loadOrgs () {
  try {
    const d = await apiPost('/approval-defs/orgs')
    state.orgs = (d && d.orgs) || []
    state.orgsErr = ''
  } catch (e) {
    state.orgsErr = e.message || String(e)
  }
  refreshChrome()
}

async function loadIdn () {
  if (state.idn.loaded) return
  state.idn.loaded = true
  try {
    const mode = await apiPost('/identity/mode').catch(() => null)
    state.idn.mode = mode && mode.mode ? mode.mode : null
    if (!state.idn.mode || state.idn.mode === 'local') {
      const [u, r, p] = await Promise.all([
        apiPost('/identity/list', { entity: 'users' }).catch(() => ({ items: [] })),
        apiPost('/identity/list', { entity: 'roles' }).catch(() => ({ items: [] })),
        apiPost('/identity/list', { entity: 'positions' }).catch(() => ({ items: [] })),
      ])
      state.idn.users = (u && u.items) || []
      state.idn.roles = (r && r.items) || []
      state.idn.positions = (p && p.items) || []
    }
  } catch { /* 目录拿不到时退化为纯手输 */ }
  refreshProperty()
}

/** 载入（组织 × 流程）全部上下文：本组织文档 + 画布 XML + coverage。画布 DOM 不重建。 */
async function loadContext () {
  if (!state.defKey || !state.orgId) return
  state.busy = true
  refreshChrome()
  try {
    const [detail, xml] = await Promise.all([
      apiPost('/approval-defs/detail', { defKey: state.defKey, orgId: state.orgId }),
      apiPost('/definitions/detail', { key: state.defKey }).catch(() => null),
    ])
    state.activeVersion = detail && detail.activeVersion != null ? detail.activeVersion : null
    state.localNodes = JSON.parse(JSON.stringify((detail && detail.nodes) || {}))
    state.bpmnName = (xml && xml.name) || state.defKey
    const raw = (xml && xml.bpmnXml) || ''
    state.autoLayout = !!raw && !/<bpmndi[:\s>]/i.test(raw)
    state.bpmnXml = ensureDiagramXml(raw)
    state.coverage = null
    await loadCoverage()
    await ensureParentCfg()
    if (state.modeler && state.bpmnXml) await openDiagram(state.bpmnXml)
    else bootCanvas(currentRoot())
  } catch (e) { toast('审批定义加载失败: ' + e.message) }
  state.busy = false
  refreshChrome()
}

async function loadCoverage () {
  if (!state.defKey || !state.orgId) return
  try {
    const d = await apiPost('/approval-defs/coverage', { defKey: state.defKey, orgId: state.orgId })
    state.coverage = d || { nodes: [] }
    renderCoverageOverlays()
  } catch (e) { state.coverage = { nodes: [] } }
}

/** 选中节点的「上级生效配置」只读快照：coverage 给出来源组织，detail(defKey, fromOrg) 给出值。 */
async function ensureParentCfg () {
  const node = state.selId
  const cov = state.coverage && (state.coverage.nodes || []).find((n) => n.nodeBpmnId === node)
  if (!node || !isApprovalNode(node) || !cov || !cov.resolved || !cov.resolvedFromOrg || cov.resolvedFromOrg === state.orgId) {
    state.parentCfg = null
    refreshProperty()
    return
  }
  try {
    const d = await apiPost('/approval-defs/detail', { defKey: state.defKey, orgId: cov.resolvedFromOrg })
    const cfg = d && d.nodes ? d.nodes[node] : null
    state.parentCfg = { fromOrg: cov.resolvedFromOrg, cfg: cfg ? normalizeForSave(cfg) : null }
  } catch { state.parentCfg = null }
  refreshProperty()
}

function currentRoot () {
  for (const host of state.hosts) {
    if (host && host.isConnected) return hostRoot(host)
  }
  return null
}

/** 空态 → 正式布局的整页重建（拿到 initialContext 后调用；root 上的 chrome 委托已绑定不重复）。 */
function remountAll (host) {
  const root = hostRoot(host)
  if (!root) return
  root.innerHTML = `<style>${styleCss()}</style><div class="apc" data-theme="light">${pageHtml()}</div>`
  applyCanvasTheme(root)
}

// ————————————————————— 无 DI 自动布局：按流程结构生成 BPMNDiagram 注入 —————————————————————

const AP_SHAPE_SIZE = {
  startEvent: [36, 36], endEvent: [36, 36],
  intermediateCatchEvent: [36, 36], intermediateThrowEvent: [36, 36], boundaryEvent: [36, 36],
  exclusiveGateway: [50, 50], parallelGateway: [50, 50], inclusiveGateway: [50, 50],
  complexGateway: [50, 50], eventBasedGateway: [50, 50],
  userTask: [100, 80], serviceTask: [100, 80], task: [100, 80], manualTask: [100, 80],
  receiveTask: [100, 80], scriptTask: [100, 80], businessRuleTask: [100, 80], sendTask: [100, 80],
  callActivity: [110, 80], subProcess: [130, 90],
}
const AP_DEFAULT_SIZE = [100, 80]

/** XML 无 bpmndi 段时按「顺序流拓扑分层 → 行布局（竖向流程，对齐流程设计器方向）」自动生成 DI；解析失败原样返回（画布留空 + 右栏清单兜底）。 */
function ensureDiagramXml (xml) {
  if (!xml || /<bpmndi[:\s>]/i.test(xml)) return xml
  try {
    const doc = new DOMParser().parseFromString(xml, 'text/xml')
    if (doc.getElementsByTagName('parsererror').length) return xml
    const defs = doc.documentElement
    const proc = Array.from(defs.children).find((el) => /(^|:)process$/.test(el.tagName))
    if (!proc) return xml
    const nodes = [], flows = []
    for (const el of proc.children) {
      const tag = el.tagName.replace(/^.*:/, '')
      const id = el.getAttribute('id')
      if (!id) continue
      if (tag === 'sequenceFlow') flows.push({ id, src: el.getAttribute('sourceRef'), dst: el.getAttribute('targetRef'), name: el.getAttribute('name') || '' })
      else if (AP_SHAPE_SIZE[tag] || /Task$/.test(tag)) nodes.push({ id, tag })
    }
    if (!nodes.length) return xml
    // Kahn 分层（最长路径层级）；环上剩余节点排在最深一层 +1，避免死循环
    const byId = new Map(nodes.map((n) => [n.id, n]))
    const outs = new Map(nodes.map((n) => [n.id, []]))
    const indeg = new Map(nodes.map((n) => [n.id, 0]))
    for (const f of flows) {
      if (!byId.has(f.src) || !byId.has(f.dst) || f.src === f.dst) continue
      outs.get(f.src).push(f.dst)
      indeg.set(f.dst, indeg.get(f.dst) + 1)
    }
    const level = new Map()
    const queue = nodes.filter((n) => (indeg.get(n.id) || 0) === 0).map((n) => n.id)
    for (const id of queue) level.set(id, 0)
    let head = 0
    while (head < queue.length) {
      const id = queue[head++]
      for (const nx of outs.get(id) || []) {
        level.set(nx, Math.max(level.get(nx) || 0, level.get(id) + 1))
        indeg.set(nx, indeg.get(nx) - 1)
        if (indeg.get(nx) === 0) queue.push(nx)
      }
    }
    let maxLv = 0
    for (const v of level.values()) if (v > maxLv) maxLv = v
    for (const n of nodes) if (!level.has(n.id)) level.set(n.id, maxLv + 1)
    // 行布局（竖向流程，对齐流程设计器方向）：层为行自上而下，行内水平居中
    const rows = new Map()
    for (const n of nodes) {
      const lv = level.get(n.id)
      if (!rows.has(lv)) rows.set(lv, [])
      rows.get(lv).push(n)
    }
    const Y0 = 80, XMID = 80, GAP_Y = 70, GAP_X = 34
    let y = Y0
    const pos = new Map()
    for (const lv of [...rows.keys()].sort((a, b) => a - b)) {
      const row = rows.get(lv)
      const sizes = row.map((n) => AP_SHAPE_SIZE[n.tag] || AP_DEFAULT_SIZE)
      const rowH = Math.max(...sizes.map((s) => s[1]))
      const rowW = sizes.reduce((a, s) => a + s[0], 0) + GAP_X * (row.length - 1)
      let x = XMID - rowW / 2
      row.forEach((n, i) => {
        const s = sizes[i]
        pos.set(n.id, { x, y: y + (rowH - s[1]) / 2, w: s[0], h: s[1] })
        x += s[0] + GAP_X
      })
      y += rowH + GAP_Y
    }
    // 生成 DI（DOM API，命名空间前缀安全）
    const NS = {
      bpmndi: 'http://www.omg.org/spec/BPMN/20100524/DI',
      dc: 'http://www.omg.org/spec/DD/20100524/DC',
      di: 'http://www.omg.org/spec/DD/20100524/DI',
    }
    defs.setAttribute('xmlns:bpmndi', NS.bpmndi)
    defs.setAttribute('xmlns:dc', NS.dc)
    defs.setAttribute('xmlns:di', NS.di)
    const diagram = doc.createElementNS(NS.bpmndi, 'bpmndi:BPMNDiagram')
    diagram.setAttribute('id', 'apw_auto_diagram_1')
    const plane = doc.createElementNS(NS.bpmndi, 'bpmndi:BPMNPlane')
    plane.setAttribute('id', 'apw_auto_plane_1')
    plane.setAttribute('bpmnElement', proc.getAttribute('id') || 'Process_1')
    for (const n of nodes) {
      const p = pos.get(n.id)
      const s = AP_SHAPE_SIZE[n.tag] || AP_DEFAULT_SIZE
      const sh = doc.createElementNS(NS.bpmndi, 'bpmndi:BPMNShape')
      sh.setAttribute('id', 'apw_sh_' + n.id)
      sh.setAttribute('bpmnElement', n.id)
      const b = doc.createElementNS(NS.dc, 'dc:Bounds')
      b.setAttribute('x', Math.round(p.x)); b.setAttribute('y', Math.round(p.y))
      b.setAttribute('width', s[0]); b.setAttribute('height', s[1])
      sh.appendChild(b)
      plane.appendChild(sh)
    }
    for (const f of flows) {
      if (!pos.has(f.src) || !pos.has(f.dst)) continue
      const a = pos.get(f.src), b = pos.get(f.dst)
      const edge = doc.createElementNS(NS.bpmndi, 'bpmndi:BPMNEdge')
      edge.setAttribute('id', 'apw_ed_' + f.id)
      edge.setAttribute('bpmnElement', f.id)
      const wp = (px, py) => {
        const w = doc.createElementNS(NS.di, 'di:waypoint')
        w.setAttribute('x', Math.round(px)); w.setAttribute('y', Math.round(py))
        edge.appendChild(w)
      }
      if (b.y >= a.y + a.h) {
        // 前向（向下）：上缘中点出 → 下缘中点入
        wp(a.x + a.w / 2, a.y + a.h); wp(b.x + b.w / 2, b.y)
      } else {
        // 回边/同层：右缘出、右侧绕行、右缘入
        const dx = Math.max(a.x + a.w, b.x + b.w) + 36
        wp(a.x + a.w, a.y + a.h / 2); wp(dx, a.y + a.h / 2); wp(dx, b.y + b.h / 2); wp(b.x + b.w, b.y + b.h / 2)
      }
      // 带 name 的连线显式摆标签（竖向分支夹角小，缺省位会与节点名/另一分支标签重叠）；
      // 按目标相对源的水平侧向外偏，左右分支标签自然分开
      if (f.name) {
        const mx = (a.x + a.w / 2 + b.x + b.w / 2) / 2
        const my = (a.y + a.h / 2 + b.y + b.h / 2) / 2
        const side = (b.x + b.w / 2) >= (a.x + a.w / 2) ? 1 : -1
        const label = doc.createElementNS(NS.bpmndi, 'bpmndi:BPMNLabel')
        const lbb = doc.createElementNS(NS.dc, 'dc:Bounds')
        lbb.setAttribute('x', Math.round(mx + side * 10 - 45))
        lbb.setAttribute('y', Math.round(my - 7))
        lbb.setAttribute('width', 90)
        lbb.setAttribute('height', 14)
        label.appendChild(lbb)
        edge.appendChild(label)
      }
      plane.appendChild(edge)
    }
    diagram.appendChild(plane)
    defs.appendChild(diagram)
    return new XMLSerializer().serializeToString(doc)
  } catch { return xml }
}

// ————————————————————— bpmn-js（只读装载） —————————————————————

let _bpmnLoad = null
function ensureBpmnJs () {
  if (window.BpmnJS) return Promise.resolve()
  if (_bpmnLoad) return _bpmnLoad
  _bpmnLoad = new Promise((resolve, reject) => {
    const s = document.createElement('script')
    s.src = `${bpmnBase()}/bpmn-modeler.production.min.js`
    s.onload = resolve
    s.onerror = () => reject(new Error('bpmn-js 加载失败（检查网络/CDN）'))
    document.head.appendChild(s)
  })
  return _bpmnLoad
}

function injectBpmnCss (root) {
  if (!document.head.querySelector('style[data-bpmn-font]')) {
    const st = document.createElement('style')
    st.setAttribute('data-bpmn-font', '1')
    const bb = bpmnBase()
    st.textContent = `@font-face{font-family:'bpmn';font-style:normal;font-weight:normal;
      src:url('${bb}/assets/bpmn-font/font/bpmn.woff2') format('woff2'),
          url('${bb}/assets/bpmn-font/font/bpmn.woff') format('woff'),
          url('${bb}/assets/bpmn-font/font/bpmn.ttf') format('truetype');}`
    document.head.appendChild(st)
  }
  if (root.querySelector('link[data-bpmn-css]')) return
  for (const f of ['assets/diagram-js.css', 'assets/bpmn-js.css', 'assets/bpmn-font/css/bpmn.css']) {
    const l = document.createElement('link')
    l.rel = 'stylesheet'
    l.href = `${bpmnBase()}/${f}`
    l.setAttribute('data-bpmn-css', '1')
    root.appendChild(l)
  }
}

/** bpmn-js 中文词典（只读展示用精简集；措辞与设计工作台对齐——串行会签）。 */
const ZH_DICT = {
  'Append Element': '追加元素',
  'Change type': '改变类型',
  'Connect using': '连接',
  'Delete': '删除',
  'Remove': '移除',
  'Activate the global connect tool': '启动全局连接工具',
  'Append {type}': '追加 {type}',
  'Add lane above': '在上方添加道',
  'Add lane below': '在下方添加道',
  'Lane above': '上方道',
  'Lane below': '下方道',
  'Divide into two lanes': '分成两道',
  'Divide into three lanes': '分成三道',
  'Add task': '添加任务',
  'Embedded Task': '内嵌任务',
  'Start Event': '开始事件',
  'Intermediate Event': '中间事件',
  'End Event': '结束事件',
  'Task': '任务',
  'User Task': '用户任务',
  'Service Task': '服务任务',
  'Call Activity': '调用活动',
  'Sub Process': '子流程',
  'Exclusive Gateway': '互斥网关',
  'Parallel Gateway': '并行网关',
  'Inclusive Gateway': '相容网关',
  'Complex Gateway': '复杂网关',
  'Event based Gateway': '事件网关',
  'Sequence Flow': '顺序流',
  'Data Store Reference': '数据存储引用',
  'Data Object Reference': '数据对象引用',
  'Multi-instance': '多实例',
  'Sequential multi-instance': '串行会签',
  'Parallel multi-instance': '并行会签',
  'Create expanded element': '创建展开元素',
  'Loop': '循环',
  'Parallel multi-instance marker': '并行会签标记',
  'Sequential multi-instance marker': '串行会签标记',
  'Collections of data objects': '数据对象集合',
}
const ZH_TRANSLATE_MODULE = {
  // ['value'] 注入的是函数本身（对齐 design-workbench）；多包一层工厂会让 bpmn 内置文案变成函数源码
  translate: ['value', (word) => (ZH_DICT[word] || word)],
}

async function bootCanvas (root) {
  if (!root) root = currentRoot()
  const canvasEl = root && root.querySelector('[data-apc-canvas]')
  if (!canvasEl) return
  try {
    injectBpmnCss(root)
    await ensureBpmnJs()
    if (state.modeler && state.canvasEl && state.canvasEl.isConnected && state.canvasEl === canvasEl) {
      try { state.modeler.get('canvas').resized() } catch {}
      renderCoverageOverlays()
      if (state.bpmnXml) await openDiagram(state.bpmnXml)
      return
    }
    if (state.modeler) { try { state.modeler.destroy() } catch {} state.modeler = null }
    await waitForSize(canvasEl)
    // 只读画布：不绑 keyboard（避免 Delete/Ctrl+Z 在内存里增删节点导致覆盖层错乱）
    state.modeler = new window.BpmnJS({
      container: canvasEl,
      additionalModules: [ZH_TRANSLATE_MODULE],
    })
    state.canvasEl = canvasEl
    state.modeler.on('selection.changed', (e) => {
      state.selId = e.newSelection.length === 1 ? e.newSelection[0].id : null
      refreshProperty()
      if (state.selId) ensureParentCfg()
    })
    if (state.bpmnXml) await openDiagram(state.bpmnXml)
    if (state.coverage) renderCoverageOverlays()
  } catch (err) {
    toast('画布启动失败: ' + err.message)
    console.error(err)
  }
}

function waitForSize (el, tries = 40) {
  return new Promise((resolve) => {
    let n = 0
    const chk = () => {
      const r = el.getBoundingClientRect()
      if ((r.width > 20 && r.height > 20) || n++ >= tries) { resolve(); return }
      // setTimeout 轮询（渲染管线挂起时 rAF 不触发，会卡死画布装载）
      setTimeout(chk, 50)
    }
    chk()
  })
}

/** 只读装载：不调 modeling、不注册 palette；仅补命名空间声明避免未知属性导入警告。 */
async function openDiagram (xml) {
  const m = state.modeler
  if (!m || !xml) return
  try {
    let fixed = xml
    if (!/xmlns:(flowable|cmx)=/.test(fixed)) {
      fixed = fixed.replace(/<bpmn:definitions\b/, (s) => s +
        ' xmlns:flowable="http://flowable.org/bpmn" xmlns:cmx="http://cmx/flow"')
    }
    await m.importXML(fixed)
    // 'auto' 基准 = 居中适配（缺省贴视口原点，竖向窄图会挤在左上）
    try { m.get('canvas').zoom('fit-viewport', 'auto') } catch {}
    renderCoverageOverlays()
  } catch (e) {
    toast('流程图载入失败: ' + (e && e.message ? e.message : e))
  }
}

/** coverage overlays：每 userTask 节点叠「生效来源组织」小徽章；未解析的节点叠红色警示。 */
const COV_OVERLAY_TYPE = 'apw-coverage'
function renderCoverageOverlays () {
  const m = state.modeler
  if (!m) return
  let overlays, registry
  try { overlays = m.get('overlays'); registry = m.get('elementRegistry') } catch { return }
  try { overlays.remove({ type: COV_OVERLAY_TYPE }) } catch {}
  if (!state.coverage || !Array.isArray(state.coverage.nodes)) return
  for (const n of state.coverage.nodes) {
    const el = registry.get(n.nodeBpmnId)
    if (!el) continue
    let cls = 'apw-cov ok'
    let txt = n.resolved ? orgName(n.resolvedFromOrg) : '未解析'
    if (!n.resolved) cls = 'apw-cov miss'
    else if (state.orgId && n.resolvedFromOrg === state.orgId) cls = 'apw-cov self'
    const html = `<div class="${cls}" title="${esc(n.resolved ? '生效配置来自：' + orgName(n.resolvedFromOrg) : '该组织链上无生效配置，发起将被提交闸拦截')}">${esc(txt)}</div>`
    try { overlays.add(n.nodeBpmnId, COV_OVERLAY_TYPE, { position: { bottom: -8, left: -4 }, html }) } catch {}
  }
}

// ————————————————————— 页面结构 —————————————————————

function pageHtml () {
  if (!state.orgId || !state.defKey) {
    return `<section class="apc apc-blank">
      <div class="apw-empty">
        <b>未指定组织或流程</b>
        <small>请从「流程管理 → 审批定义」列表页选择组织后，点流程行的「审批定义」进入。</small>
        <button class="flow-btn" data-act="back-list">← 返回审批定义列表</button>
      </div>
    </section>`
  }
  return `<section class="apc">
    <header class="apc-top" data-apc-top>${topbarHtml()}</header>
    <div class="apc-body">
      <div class="apc-canvas-wrap">
        <div class="apc-canvas" data-apc-canvas tabindex="0"></div>
        ${state.autoLayout ? '<span class="apc-autofit" title="源 BPMN 无图形信息（bpmndi），已按流程结构自动排版">自动布局 · 源流程无图形信息</span>' : ''}
        <div class="apw-cov-legend">
          <span class="apw-cov self">本组织</span><span class="apw-cov ok">继承上级</span><span class="apw-cov miss">未解析</span>
        </div>
      </div>
      <aside class="apc-prop" data-apc-prop>${propertyHtml()}</aside>
    </div>
    <div class="apc-dlg" data-apc-dlg>${saveDialogHtml()}${verDialogHtml()}${dangDialogHtml()}${leaveDialogHtml()}</div>
  </section>`
}

function topbarHtml () {
  const orgBit = `<span class="flow-crumb-item"><label>组织机构：</label>${esc(orgName(state.orgId))}</span>`
  const flowBit = `<span class="flow-crumb-item"><label>流程名称：</label>${esc(state.bpmnName || state.defKey)}<small class="mono"> ${esc(state.defKey)}</small></span>`
  const verBit = state.activeVersion != null ? `v${state.activeVersion}` : '无配置'
  return `
    <button class="flow-btn slim" data-act="back-list" title="返回审批定义列表">← 返回列表</button>
    <span class="flow-tb-div"></span>
    <span class="flow-crumb">${orgBit}${flowBit}</span>
    <span class="flow-tag ${state.activeVersion != null ? 'brand' : 'warn'}">${verBit}</span>
    ${state.dirty ? '<span class="flow-tag warn">未保存</span>' : ''}
    <span class="flow-sp"></span>
    <button class="flow-btn slim" data-act="coverage-reload" title="重新解析覆盖面（组织树变更后刷新继承结果）">⟳ 覆盖面</button>
    <button class="flow-btn" data-act="versions" title="修改记录（版本列表即审计视图）"><ui5-icon name="history"></ui5-icon> 修改记录</button>
    <button class="flow-btn danger" data-act="delete-def" ${state.activeVersion != null ? '' : 'disabled'} title="删除本组织对该流程的审批定义（含全部版本）">删除</button>
    <span class="flow-tb-div"></span>
    <button class="flow-btn slim" data-act="dangling" title="悬空对账：组织树中已不存在的组织仍持有配置">悬空对账</button>
    <button class="flow-btn primary" data-act="save" ${state.busy ? 'disabled' : ''} title="保存（整体新版本并激活；确认框展示覆盖面 diff）">保存</button>`
}

// ————————————————————— 右侧属性面板 —————————————————————

function propertyHtml () {
  const node = state.selId
  const cov = state.coverage && (state.coverage.nodes || []).find((n) => n.nodeBpmnId === node)
  if (!node) {
    return `<div class="apc-prop-head"><div><b>节点覆盖面</b><span>点击画布节点编辑；或从下方清单进入</span></div></div>
      <div class="apw-cov-list">${coverageListHtml()}</div>
      <div class="apw-empty small">提交发起时逐节点解析，缺一即被<b>提交闸</b>拦截并列全缺失清单。</div>`
  }
  const info = canvasElementInfo(node)
  if (info && !/UserTask$/.test(info.type)) {
    // 非 userTask（开始/结束事件、网关等流程走向节点）不承载审批办理，不给配置入口
    return `<div class="apc-prop-head">
        <div><b>${esc(info.name || node)}</b><span>${esc(node)} · 流程走向节点</span></div>
      </div>
      <div class="apw-empty small">该节点为<b>流程走向节点</b>（事件 / 网关），不承载审批办理，无需配置审批人。<br>仅 ${'<b>userTask</b>'} 审批节点（如「发起人确认」「主数据审批」）需要配置。</div>`
  }
  const cfg = state.localNodes[node] || emptyNodeCfg()
  const name = (cov && cov.nodeName) || (info && info.name) || node
  return `<div class="apc-prop-head">
      <div><b>${esc(name)}</b><span>${esc(node)} · ${esc(cov ? (cov.resolved ? '生效来自 ' + orgName(cov.resolvedFromOrg) : '本组织链未解析') : '')}</span></div>
      ${cov ? `<span class="flow-tag ${cov.resolved ? (cov.resolvedFromOrg === state.orgId ? 'brand' : '') : 'warn'}">${cov.resolved ? (cov.resolvedFromOrg === state.orgId ? '本组织生效' : '继承生效') : '未解析'}</span>` : ''}
    </div>
    <div class="apw-form">
      <div class="apw-group-title">基本属性</div>
      <div class="flow-field"><label>节点编号</label><span class="mono">${esc(node)}</span></div>
      <div class="flow-field"><label>节点名称</label><span>${esc(name)}</span></div>
      <div class="apw-group-title">审批对象</div>
      ${inheritBlockHtml(cfg, cov)}
      ${cfg.inherit ? '' : cfgEditorHtml(cfg)}
    </div>`
}

/** 画布元素信息（type/name）——判定审批节点口径用；registry 未就绪返回 null。 */
function canvasElementInfo (id) {
  if (!id) return null
  try {
    const el = state.modeler && state.modeler.get('elementRegistry').get(id)
    if (!el) return null
    const bo = el.businessObject || {}
    return { type: bo.$type || el.type || '', name: bo.name || null }
  } catch { return null }
}

/** 该节点是否审批节点（bpmn userTask，与后端 IR/提交闸口径一致）；
 *  registry 不可用时回退 coverage 清单（后端只列 userTask）。 */
function isApprovalNode (id) {
  if (!id) return false
  const info = canvasElementInfo(id)
  if (info) return /UserTask$/.test(info.type)
  const cov = state.coverage && (state.coverage.nodes || []).find((n) => n.nodeBpmnId === id)
  return !!cov
}

/** 继承上级块：开=显示生效来源 + 上级生效值；关=完整编辑器。
 *  缺省勾选（后端缺省语义 inherit=true=继承）；上级链无配置时警示（发起将被提交闸拦截）。 */
function inheritBlockHtml (cfg, cov) {
  const from = cov && cov.resolved ? orgName(cov.resolvedFromOrg) : ''
  const p = state.parentCfg
  const pSum = p && p.cfg ? cfgSummary(p.cfg) : (cov && cov.resolved ? '（上级配置为继承占位）' : '')
  return `<label class="apw-inherit ${cfg.inherit ? 'on' : ''}">
    <input type="checkbox" data-apw-inherit ${cfg.inherit ? 'checked' : ''}>
    <span class="apw-inherit-txt"><b>继承上级组织配置</b>
      <small>${cfg.inherit
        ? (from ? `生效配置来自：${esc(from)}${pSum ? ' — ' + esc(pSum) : ''}` : '上级组织链上无生效配置（发起将被提交闸拦截）——可在本组织取消勾选单独配置，或先为上级组织配置')
        : '本组织单独配置（保存后覆盖上级）'}</small>
    </span>
  </label>`
}

/** 节点配置编辑器主体（inherit=false 时渲染）。 */
function cfgEditorHtml (cfg) {
  return `
    <div class="flow-field"><label>处理方式</label>
      <div class="apw-seg">
        ${MODES.map((m) => `<button class="apw-seg-btn ${cfg.mode === m.v ? 'on' : ''}" data-apw-mode="${m.v}" title="${esc(m.hint)}">${esc(m.label)}</button>`).join('')}
      </div>
      <small class="apw-hint">${esc((MODES.find((m) => m.v === cfg.mode) || {}).hint || '')}</small>
    </div>
    <div class="flow-field"><label>审批对象（办理人规则，支持多类组合）</label>
      ${objectsEditorHtml(cfg.objects || [], 'objects')}
      <small class="apw-hint">双通道组合语义：仅对象 → 对象解析人集即办理人；仅元素集合变量 → 元素值即用户直派；两者同配 → 元素插值后逐条解析。值支持插值模板 <code>\${item.字段}</code>。</small>
    </div>
    <div class="apw-grid2">
      <div class="flow-field"><label>元素集合变量（通道 B，可空）</label>
        <input class="flow-input" data-apw-f="collectionVar" value="${esc(cfg.collectionVar || '')}" placeholder="如 approverList">
      </div>
      <div class="flow-field"><label>元素变量（子任务携带，可空）</label>
        <input class="flow-input" data-apw-f="elementVar" value="${esc(cfg.elementVar || '')}" placeholder="如 currentItem">
      </div>
    </div>
    <div class="apw-grid2">
      <div class="flow-field"><label>完成条件（可空；或签缺省 ≥1 人通过）</label>
        <input class="flow-input" data-apw-f="completionCondition" value="${esc(cfg.completionCondition || '')}" placeholder="\${nrOfCompletedInstances} >= 2">
      </div>
      <div class="flow-field"><label>人员指定方式</label>
        <ui5-select data-apw-f="assignWay" disabled title="P0 固定「不指定」；「由制单/上级节点指定」为 P1">
          <ui5-option value="NONE" selected>不指定（P0）</ui5-option>
          <ui5-option value="BY_INITIATOR_NODE" disabled>由制单节点指定（P1）</ui5-option>
          <ui5-option value="BY_SUPERIOR_NODE" disabled>由上级节点指定（P1）</ui5-option>
        </ui5-select>
      </div>
    </div>
    <div class="flow-field"><label>空审批人策略</label>
      <div class="apw-seg">
        ${EMPTYS.map((m) => `<button class="apw-seg-btn ${cfg.emptyPolicy === m.v ? 'on' : ''}" data-apw-empty="${m.v}" title="${esc(m.hint)}">${esc(m.label)}</button>`).join('')}
      </div>
      ${cfg.emptyPolicy === 'ASSIGN' ? `<input class="flow-input" data-apw-f="fallbackAssignee" value="${esc(cfg.fallbackAssignee || '')}" placeholder="兜底办理人 user id（为空/无效仍落异常）" style="margin-top:6px">` : ''}
      <small class="apw-hint">${esc((EMPTYS.find((m) => m.v === cfg.emptyPolicy) || {}).hint || '')}</small>
    </div>
    <div class="flow-field"><label>发起人自审</label>
      <div class="apw-seg">
        ${SELFS.map((m) => `<button class="apw-seg-btn ${cfg.selfApproval === m.v ? 'on' : ''}" data-apw-self="${m.v}" title="${esc(m.hint)}">${esc(m.label)}</button>`).join('')}
      </div>
      <small class="apw-hint">${esc((SELFS.find((m) => m.v === cfg.selfApproval) || {}).hint || '')}</small>
    </div>
    <div class="apw-grid2">
      <div class="flow-field"><label>节点表单（逻辑名，live 语义）</label>
        <input class="flow-input" data-apw-f="formKey" value="${esc((cfg.form && cfg.form.formKey) || '')}" placeholder="宿主页坐标注册表键，可空">
      </div>
      <div class="flow-field"><label>表单模式</label>
        <ui5-select class="apw-sel" data-apw-f="formMode">
          ${[['default', '缺省（approve）'], ['approve', 'approve'], ['edit', 'edit'], ['readonly', 'readonly']].map(([v, t]) => `<ui5-option value="${v}" ?selected="${((cfg.form && cfg.form.formMode) || 'default') === v}">${t}</ui5-option>`).join('')}
        </ui5-select>
      </div>
    </div>
    <div class="flow-field"><label>可写字段白名单（逗号分隔，空=不限制）</label>
      <input class="flow-input" data-apw-f="formFields" value="${esc((cfg.form && cfg.form.formFields || []).join(', '))}" placeholder="amount, reason">
    </div>
    <div class="flow-field"><label>抄送（办结时按最新配置展开）</label>
      ${objectsEditorHtml(cfg.cc || [], 'cc')}
    </div>`
}

/** 对象分组编辑器：按类型 chips 展示 + 「加一类」行（类型下拉 + 值输入/目录下拉）。 */
function objectsEditorHtml (objs, field) {
  const chips = objs.map((o, i) => `
    <span class="apw-chip">
      <em>${esc(KIND_LABEL[o.kind] || o.kind)}</em>
      <code>${esc(o.value || '')}</code>
      <button class="apw-chip-x" data-apw-obj-del="${field}:${i}" title="移除">×</button>
    </span>`).join('')
  return `<div class="apw-obj-box">
    <div class="apw-chips">${chips || '<span class="apw-hint">（空）</span>'}</div>
    <div class="apw-obj-add">
      <ui5-select class="apw-sel" data-apw-obj-kind>
        ${KINDS.map((k) => `<ui5-option value="${k}">${esc(KIND_LABEL[k])}</ui5-option>`).join('')}
      </ui5-select>
      <ui5-select class="apw-sel apw-sel-dir" data-apw-obj-dir><ui5-option value="">— 从目录选（可空）—</ui5-option>${dirOptionsFor('USER')}</ui5-select>
      <input class="flow-input slim" data-apw-obj-val style="flex:1 1 110px" placeholder="值（插值 \${item.x} 可）">
      <button class="flow-btn slim" data-apw-obj-add="${field}">添加</button>
    </div>
    <small class="apw-hint">指定用户/角色/岗位/部门可从目录选（外接身份模式退化手输）；部门领导值可空=实例所属组织的领导；发起人/发起人上级忽略值。</small>
  </div>`
}

function dirOptionsFor (kind) {
  let list = []
  if (kind === 'USER') list = state.idn.users.map((u) => ({ v: u.id || u.username || u.code, t: `${u.name || u.username || u.id}${u.code ? ' · ' + u.code : ''}` }))
  if (kind === 'ROLE') list = state.idn.roles.map((r) => ({ v: r.code || r.id, t: `${r.name || r.id}${r.code ? ' · ' + r.code : ''}` }))
  if (kind === 'POSITION') list = state.idn.positions.map((p) => ({ v: p.code || p.id, t: `${p.name || p.id}${p.code ? ' · ' + p.code : ''}` }))
  if (kind === 'ORG') list = state.orgs.map((o) => ({ v: o.id, t: o.name || o.id }))
  return list.map((x) => `<option value="${esc(x.v)}">${esc(x.t)}</option>`).join('')
}

/** coverage 清单（未选节点时的入口列表）。 */
function coverageListHtml () {
  const nodes = (state.coverage && state.coverage.nodes) || []
  if (!nodes.length) return `<div class="apw-hint-pad">无审批节点（该流程无 userTask）或覆盖面未加载</div>`
  return nodes.map((n) => {
    const local = state.localNodes[n.nodeBpmnId]
    return `<button class="apw-cov-item" data-apw-cov-node="${esc(n.nodeBpmnId)}">
      <span class="apw-cov-name"><b>${esc(n.nodeName || n.nodeBpmnId)}</b><small>${esc(n.nodeBpmnId)}</small></span>
      <span class="flow-tag ${n.resolved ? (n.resolvedFromOrg === state.orgId ? 'brand' : '') : 'warn'}">${n.resolved ? orgName(n.resolvedFromOrg) : '未解析'}</span>
      <span class="apw-cov-sum">${esc(local ? cfgSummary(local) : '继承上级')}</span>
    </button>`
  }).join('')
}

// ————————————————————— 对话框（页内浮层） —————————————————————

/** 保存确认：强制展示与当前激活版本的覆盖面 diff（每节点 本组织动作 / 原生效 / 新配置）。 */
function saveDialogHtml () {
  if (!state.saveDlg) return ''
  const rows = state.saveDlg.rows || []
  return `<div class="apw-mask" data-apw-dlg="save">
    <div class="apw-dialog">
      <div class="apw-dialog-head"><b>保存审批定义 — 覆盖面确认</b><button class="flow-icon-btn" data-apw-dlg-close title="关闭">×</button></div>
      <div class="apw-dialog-body">
        <p class="apw-hint">保存即整体新版本并激活。下表为与当前生效结果的对照（组织：${esc(orgName(state.orgId))}）：</p>
        <table class="apw-table">
          <thead><tr><th>节点</th><th>本组织动作</th><th>保存前生效</th><th>保存后</th></tr></thead>
          <tbody>
            ${rows.map((r) => `<tr>
              <td>${esc(r.name)}<small>${esc(r.node)}</small></td>
              <td><span class="flow-tag ${r.action === '新增' ? 'ok' : r.action === '变更' ? 'warn' : r.action === '不变' ? '' : 'brand'}">${esc(r.action)}</span></td>
              <td>${esc(r.before)}</td>
              <td>${esc(r.after)}</td>
            </tr>`).join('')}
          </tbody>
        </table>
        <div class="flow-field" style="margin-top:10px"><label>修改备注（写入修改记录）</label>
          <input class="flow-input" data-apw-note value="${esc(state.note)}" placeholder="如：财务部审批额调整为部门经理+财务总监">
        </div>
      </div>
      <div class="apw-dialog-foot">
        <button class="flow-btn" data-apw-dlg-close>取消</button>
        ${state.saveDlg.__delete
          ? '<button class="flow-btn danger" data-apw-save-ok>确认删除（不可撤销）</button>'
          : '<button class="flow-btn primary" data-apw-save-ok>确认保存（生成新版本）</button>'}
      </div>
    </div>
  </div>`
}

/** 修改记录弹框：版本列表即审计视图；可激活历史版本（回滚）。 */
function verDialogHtml () {
  if (!state.verDlg) return ''
  const vers = state.verDlg.versions || []
  return `<div class="apw-mask" data-apw-dlg="ver">
    <div class="apw-dialog wide">
      <div class="apw-dialog-head"><b>修改记录 — ${esc(state.defKey)} @ ${esc(orgName(state.orgId))}</b><button class="flow-icon-btn" data-apw-dlg-close title="关闭">×</button></div>
      <div class="apw-dialog-body">
        ${vers.length ? `<table class="apw-table">
          <thead><tr><th>版本</th><th>激活时间</th><th>操作人</th><th>备注</th><th>操作</th></tr></thead>
          <tbody>${vers.map((v) => `<tr class="${v.version === state.activeVersion ? 'cur' : ''}">
            <td><b>v${esc(v.version)}</b>${v.version === state.activeVersion ? '<span class="flow-tag brand">当前</span>' : ''}</td>
            <td>${esc(fmtT(v.activatedAt))}</td>
            <td>${esc(v.activatedBy || '—')}</td>
            <td class="apw-note">${esc(v.note || '—')}</td>
            <td>${v.version === state.activeVersion ? '—' : `<button class="flow-btn slim" data-apw-activate="${esc(v.version)}">激活此版本</button>`}</td>
          </tr>`).join('')}</tbody>
        </table>` : '<div class="apw-hint-pad">本组织对该流程还没有保存过配置</div>'}
      </div>
      <div class="apw-dialog-foot"><button class="flow-btn" data-apw-dlg-close>关闭</button></div>
    </div>
  </div>`
}

/** 悬空对账弹框：组织树中已不存在的组织仍持有配置（只展示 + 处置指引）。 */
function dangDialogHtml () {
  if (!state.dangDlg) return ''
  const items = state.dangDlg.dangling || []
  return `<div class="apw-mask" data-apw-dlg="dangling">
    <div class="apw-dialog wide">
      <div class="apw-dialog-head"><b>悬空对账 — 组织树外残留配置</b><button class="flow-icon-btn" data-apw-dlg-close title="关闭">×</button></div>
      <div class="apw-dialog-body">
        ${items.length ? `<p class="apw-hint">以下 (流程 × 组织) 的配置，其组织已不在组织树中（删除组织是悬空合法来源之一）。命中继承链时仍可能生效，请重建组织或在对应组织维度删除：</p>
        <table class="apw-table">
          <thead><tr><th>流程</th><th>组织</th><th>激活版本</th><th>更新时间</th><th>操作人</th></tr></thead>
          <tbody>${items.map((x) => `<tr>
            <td>${esc(x.defKey)}</td><td><code>${esc(x.orgId)}</code></td><td>v${esc(x.activeVersion)}</td>
            <td>${esc(fmtT(x.updatedAt))}</td><td>${esc(x.updatedBy || '—')}</td>
          </tr>`).join('')}</tbody>
        </table>` : '<div class="apw-hint-pad">✓ 无悬空配置</div>'}
      </div>
      <div class="apw-dialog-foot"><button class="flow-btn" data-apw-dlg-close>关闭</button></div>
    </div>
  </div>`
}

/** 未保存离开确认（浏览器 confirm 在 shadow/门户环境不可用，同弹框通道）。 */
function leaveDialogHtml () {
  if (!state.leaveDlg) return ''
  return `<div class="apw-mask" data-apw-dlg="leave">
    <div class="apw-dialog apw-dialog-narrow">
      <div class="apw-dialog-head"><b>有未保存的修改</b><button class="flow-icon-btn" data-apw-dlg-close title="关闭">×</button></div>
      <div class="apw-dialog-body"><p class="apw-hint">本组织对该流程的修改尚未保存，返回列表将丢弃这些改动。</p></div>
      <div class="apw-dialog-foot">
        <button class="flow-btn" data-apw-dlg-close>留下继续编辑</button>
        <button class="flow-btn danger" data-apw-leave-ok>丢弃修改并返回</button>
      </div>
    </div>
  </div>`
}

// ————————————————————— 保存 diff 计算 —————————————————————

/** 与当前生效结果对照：每节点 本组织动作 / 保存前生效 / 保存后。 */
function buildSaveDiff () {
  const cov = state.coverage && state.coverage.nodes ? state.coverage.nodes : []
  const names = {}
  for (const n of cov) names[n.nodeBpmnId] = n.nodeName || n.nodeBpmnId
  const ids = new Set([
    ...cov.map((n) => n.nodeBpmnId),
    ...Object.keys(state.localNodes).filter(isApprovalNode),
  ])
  const rows = []
  for (const id of ids) {
    const local = state.localNodes[id]
    const covN = cov.find((n) => n.nodeBpmnId === id)
    const before = covN ? (covN.resolved ? `${cfgSummary({ mode: covN.mode })} ← ${orgName(covN.resolvedFromOrg)}` : '未解析') : '（新节点）'
    let action = '不变'
    if (!covN) action = '新增'
    else if (!local) action = '清除本组织配置'
    else if (local.inherit) action = covN.resolvedFromOrg === state.orgId ? '改为继承上级' : '不变（继承上级）'
    else if (!covN.resolved) action = '新增本组织配置'
    else if (covN.resolvedFromOrg !== state.orgId) action = '本组织覆盖上级'
    else action = '变更'
    rows.push({
      node: id, name: names[id] || id, action, before,
      after: local ? (local.inherit ? '继承上级' : cfgSummary(local)) : '（移出文档，走继承）',
    })
  }
  const rank = { 变更: 0, 本组织覆盖上级: 0, 新增本组织配置: 0, 新增: 1, 改为继承上级: 2, '清除本组织配置': 2, 不变: 9, '不变（继承上级）': 9 }
  rows.sort((a, b) => (rank[a.action] ?? 5) - (rank[b.action] ?? 5) || a.node.localeCompare(b.node))
  return rows
}

async function doSave () {
  if (!state.defKey || !state.orgId) return
  await loadCoverage()
  state.saveDlg = { rows: buildSaveDiff() }
  refreshDialogs()
}

async function doSaveOk () {
  if (state.saveDlg && state.saveDlg.__delete) {
    try {
      await apiPost('/approval-defs/delete', { defKey: state.defKey, orgId: state.orgId })
      toast('已删除本组织配置')
      state.saveDlg = null
      state.activeVersion = null
      state.localNodes = {}
      state.dirty = false
      notifyListChanged()
      closeSelfTab()
    } catch (e) { toast('删除失败: ' + e.message) }
    return
  }
  try {
    const root = currentRoot()
    const noteEl = root && root.querySelector('[data-apw-note]')
    state.note = ((noteEl && noteEl.value) || '').trim()
    // 只保存审批节点（防御历史脏数据：非 userTask 的误配置不外发，保存后自然清除）
    const nodes = {}
    for (const [k, v] of Object.entries(state.localNodes)) {
      if (isApprovalNode(k)) nodes[k] = normalizeForSave(v)
    }
    const d = await apiPost('/approval-defs/save', {
      defKey: state.defKey, orgId: state.orgId,
      content: { nodes }, note: state.note || null,
    })
    state.saveDlg = null
    state.activeVersion = d && d.version != null ? d.version : state.activeVersion
    state.dirty = false
    toast(`已保存并激活 v${state.activeVersion}`)
    notifyListChanged()
    await loadContext()
  } catch (e) { toast('保存失败: ' + e.message) }
}

/** 广播列表页刷新「审批配置」列。 */
function notifyListChanged () {
  try {
    window.dispatchEvent(new CustomEvent('cmx-approval-defs-changed'))
    window.top && window.top.dispatchEvent && window.top.dispatchEvent(new CustomEvent('cmx-approval-defs-changed'))
  } catch {}
}

async function openVersions () {
  try {
    const d = await apiPost('/approval-defs/versions/list', { defKey: state.defKey, orgId: state.orgId })
    state.verDlg = { versions: (d && d.versions) || [] }
    refreshDialogs()
  } catch (e) { toast('修改记录加载失败: ' + e.message) }
}

async function activateVersion (v) {
  const version = Number(v)
  if (!version) return
  try {
    await apiPost('/approval-defs/versions/activate', { defKey: state.defKey, orgId: state.orgId, version })
    toast(`已激活历史版本 v${version}`)
    state.verDlg = null
    await loadContext()
  } catch (e) { toast('激活失败: ' + e.message) }
}

async function openDangling () {
  try {
    const d = await apiPost('/approval-defs/dangling')
    state.dangDlg = { dangling: (d && d.dangling) || [] }
    refreshDialogs()
  } catch (e) { toast('悬空对账失败: ' + e.message) }
}

function deleteDef () {
  if (state.activeVersion == null) return
  state.saveDlg = {
    rows: [{
      node: state.defKey, name: `删除本组织（${orgName(state.orgId)}）对该流程的全部审批定义`,
      action: '删除', before: `当前 v${state.activeVersion}`, after: '无配置（发起被提交闸拦截，除非子组织已自配）',
    }],
    __delete: true,
  }
  refreshDialogs()
}

// ————————————————————— 返回列表 / 关页签 —————————————————————

/** 「← 返回列表」：有未保存修改先确认；然后关自身页签（列表页签在其后自动聚焦）。
 *  关闭探测链全部失败时兜底 openNode 重新打开列表页（single）。 */
function backToList () {
  if (state.dirty) { state.leaveDlg = true; refreshDialogs(); return }
  reallyBack()
}

function reallyBack () {
  if (!closeSelfTab()) {
    // 兜底：探测链失败（非常规宿主）→ 直接打开列表页签
    try {
      const app = document.querySelector('cmx-portal-app')
      if (app && typeof app.openNode === 'function') {
        app.openNode({
          id: 'fi-gl-flow-approval-def', name: 'approval-def-list', caption: '审批定义', type: 'workspace-node',
          workspace: { content: { caption: '审批定义', views: [{ type: 'native_pages', native_page: 'portal.flow.approval-def-list', view: 'content' }] } },
        }, {})
      }
    } catch { /* 兜底也失败就只能留在此页 */ }
  }
}

/** 关当前工作区页签：优先门户内容区真实 API（portal-content-area._closeTabDirect），
 *  再探测 closeTab / closeWorkspaceNode / postMessage 链（同 task-form 口径）。
 *  nodeId 派生须与列表页 openNode 的 id 规则一致。 */
function closeSelfTab () {
  const key = `${state.orgId}--${state.defKey}`.replace(/[^A-Za-z0-9_-]+/g, '_')
  const nodeId = `portal.flow.approval-def-config-${key}`
  try {
    const app = document.querySelector('cmx-portal-app')
    const area = app && app.shadowRoot && app.shadowRoot.querySelector('portal-content-area')
    if (area && typeof area._closeTabDirect === 'function') { area._closeTabDirect(nodeId); return true }
    if (area && typeof area._removeTabIds === 'function') { area._removeTabIds([nodeId]); return true }
  } catch { /* 拿不到内容区走探测链 */ }
  const targets = [window, window.parent, window.top, globalThis].filter(Boolean)
  for (const t of targets) {
    try {
      if (typeof t.closeTab === 'function') { t.closeTab(nodeId); return true }
      if (typeof t.closeWorkspaceNode === 'function') { t.closeWorkspaceNode(nodeId); return true }
    } catch {}
  }
  try {
    window.top && window.top.postMessage && window.top.postMessage({ type: 'closeTab', payload: { id: nodeId } }, '*')
    document.dispatchEvent(new CustomEvent('cmx-close-workspace-node', { detail: { id: nodeId }, bubbles: true, composed: true }))
  } catch {}
  return false
}

// ————————————————————— 事件绑定 —————————————————————

function bindChrome (root) {
  // chrome 委托挂在 root（不随 innerHTML 重建）：防重绑；property 区元素每次重建，重绑安全
  if (root.__apcChromeBound) return
  root.__apcChromeBound = true
  // Esc 关闭最上层弹框
  root.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return
    if (state.saveDlg || state.verDlg || state.dangDlg || state.leaveDlg) {
      state.saveDlg = null; state.verDlg = null; state.dangDlg = null; state.leaveDlg = false
      refreshDialogs()
    }
  })
  root.addEventListener('click', (e) => {
    if (e.target.closest('[data-apw-dlg-close]')) {
      state.saveDlg = null; state.verDlg = null; state.dangDlg = null; state.leaveDlg = false
      refreshDialogs(); return
    }
    if (e.target.closest('[data-apw-save-ok]')) { doSaveOk(); return }
    if (e.target.closest('[data-apw-leave-ok]')) {
      state.leaveDlg = false; state.dirty = false; refreshDialogs(); reallyBack(); return
    }
    if (e.target.closest('[data-act="back-list"]')) { backToList(); return }
    const actBtn = e.target.closest('[data-apw-activate]')
    if (actBtn) { activateVersion(actBtn.getAttribute('data-apw-activate')); return }
    const tbBtn = e.target.closest('[data-act]')
    if (!tbBtn) return
    const act = tbBtn.getAttribute('data-act')
    if (act === 'save') doSave()
    if (act === 'coverage-reload') loadCoverage().then(() => toast('覆盖面已刷新'))
    if (act === 'versions') openVersions()
    if (act === 'dangling') openDangling()
    if (act === 'delete-def') deleteDef()
  })
}

function bindProperty (root) {
  const prop = root.querySelector('[data-apc-prop]')
  if (!prop) return
  prop.addEventListener('click', (e) => {
    const covBtn = e.target.closest('[data-apw-cov-node]')
    if (covBtn) { selectCanvasNode(covBtn.getAttribute('data-apw-cov-node')); return }
    const cfg = state.selId ? (state.localNodes[state.selId] || emptyNodeCfg()) : null
    if (!cfg) return
    if (e.target.closest('[data-apw-mode]')) { cfg.mode = e.target.closest('[data-apw-mode]').getAttribute('data-apw-mode'); touch(cfg) }
    if (e.target.closest('[data-apw-empty]')) { cfg.emptyPolicy = e.target.closest('[data-apw-empty]').getAttribute('data-apw-empty'); touch(cfg) }
    if (e.target.closest('[data-apw-self]')) { cfg.selfApproval = e.target.closest('[data-apw-self]').getAttribute('data-apw-self'); touch(cfg) }
    const addBtn = e.target.closest('[data-apw-obj-add]')
    if (addBtn) addObj(addBtn.getAttribute('data-apw-obj-add'), prop, cfg)
    const delBtn = e.target.closest('[data-apw-obj-del]')
    if (delBtn) {
      const [field, idx] = delBtn.getAttribute('data-apw-obj-del').split(':')
      const arr = field === 'cc' ? cfg.cc : cfg.objects
      arr.splice(Number(idx), 1)
      touch(cfg)
    }
  })
  const inherit = prop.querySelector('[data-apw-inherit]')
  if (inherit) inherit.addEventListener('change', () => {
    const cfg = state.localNodes[state.selId] || emptyNodeCfg()
    cfg.inherit = inherit.checked
    state.localNodes[state.selId] = cfg
    state.dirty = true
    refreshTopbar()
    ensureParentCfg()
    refreshProperty()
  })
  for (const el of prop.querySelectorAll('[data-apw-f]')) {
    // ui5-select 派发 change、input 由文本框派发——两类控件统一双挂
    const handler = () => {
      const cfg = state.localNodes[state.selId]
      if (!cfg) return
      const f = el.getAttribute('data-apw-f')
      if (f === 'collectionVar') cfg.collectionVar = el.value.trim() || null
      else if (f === 'elementVar') cfg.elementVar = el.value.trim() || null
      else if (f === 'completionCondition') cfg.completionCondition = el.value.trim() || null
      else if (f === 'fallbackAssignee') cfg.fallbackAssignee = el.value.trim() || null
      else if (f === 'formKey') { cfg.form = cfg.form || {}; cfg.form.formKey = el.value.trim() || null }
      else if (f === 'formMode') { cfg.form = cfg.form || {}; const v = el.value || 'default'; cfg.form.formMode = v === 'default' ? null : v }
      else if (f === 'formFields') { cfg.form = cfg.form || {}; cfg.form.formFields = el.value.split(/[,，]/).map((s) => s.trim()).filter(Boolean) }
      if (!cfg.__touched) { cfg.__touched = true; state.localNodes[state.selId] = cfg }
      state.dirty = true
      refreshTopbar()
    }
    el.addEventListener('input', handler)
    el.addEventListener('change', handler)
  }
  // 对象编辑器「类型下拉」联动目录下拉选项
  const kindSel = prop.querySelector('[data-apw-obj-kind]')
  if (kindSel) kindSel.addEventListener('change', () => {
    const dir = prop.querySelector('[data-apw-obj-dir]')
    if (!dir) return
    dir.innerHTML = '<ui5-option value="">— 从目录选（可空）—</ui5-option>' + dirOptionsFor(kindSel.value)
  })
}

/** 画布点节点 → 右栏同步（selection.changed 触发 refreshProperty）。 */
function selectCanvasNode (id) {
  state.selId = id
  const m = state.modeler
  if (m) {
    try {
      const el = m.get('elementRegistry').get(id)
      if (el) { m.get('selection').select(el); return }
    } catch { /* 画布不可用时只设 selId */ }
  }
  refreshProperty()
  ensureParentCfg()
}

/** 显式配置动作：任何编辑都视为「本组织单独配置」（inherit=false，与后端语义一致）。 */
function touch (cfg) {
  if (!state.selId) return
  cfg.inherit = false
  delete cfg.__touched
  state.localNodes[state.selId] = cfg
  state.dirty = true
  refreshTopbar()
  refreshProperty()
}

function addObj (field, root, cfg) {
  const kindSel = root.querySelector('[data-apw-obj-kind]')
  const dirSel = root.querySelector('[data-apw-obj-dir]')
  const valInp = root.querySelector('[data-apw-obj-val]')
  if (!kindSel) return
  const kind = kindSel.value
  let value = (valInp && valInp.value.trim()) || (dirSel && dirSel.value) || ''
  if (kind === 'INITIATOR' || kind === 'INITIATOR_LEADER') value = ''
  if (kind === 'ORG_LEADER' && !value) value = ''
  if ((kind === 'USER' || kind === 'ROLE' || kind === 'POSITION' || kind === 'ORG') && !value) {
    toast('请先从目录选择或输入值')
    return
  }
  const arr = field === 'cc' ? (cfg.cc = cfg.cc || []) : (cfg.objects = cfg.objects || [])
  if (arr.some((o) => o.kind === kind && o.value === value)) { toast('该对象已存在'); return }
  arr.push({ kind, value })
  if (valInp) valInp.value = ''
  touch(cfg)
}

// ————————————————————— 样式（令牌层派生，零硬编码） —————————————————————

function styleCss () {
  return `
  /* 设计令牌层：页面骨架接 Neo 视觉语言——强调色挂 --neo-accent（跟随门户 Neo 强调色），
     边框/玻璃/成功/警告一律 var(--neo-*) 优先 + var(--sap*) 派生（light/dark 自动翻，写死值仅 fallback）。
     注意：注释文本里不能出现星号斜杠序列（会提前闭合注释吞掉后续规则）。 */
  .apc{
    --brand:var(--neo-accent,var(--neo-cyan,#00b4d8));
    --brand-ink:var(--sapButton_Emphasized_TextColor,#fff);
    --ink:var(--sapTextColor,#1d2d3e);
    --muted:var(--sapContent_LabelColor,#6a6d70);
    --line:var(--neo-border,color-mix(in srgb,var(--brand) 26%,var(--sapGroup_ContentBorderColor,#d9d9d9)));
    --line-soft:var(--neo-border-subtle,color-mix(in srgb,var(--brand) 12%,var(--sapGroup_TitleBorderColor,#e9e9e9)));
    --brand-line:var(--line);
    --surface:var(--sapBackgroundColor,var(--sapList_Background,#f7f7f7));
    --tile:var(--sapList_Background,#fff);
    --header:var(--sapList_HeaderBackground,var(--sapTile_Background,#fbfdff));
    --glass:var(--neo-glass,color-mix(in srgb,var(--tile) 88%,transparent));
    --ok:var(--neo-mint,var(--sapPositiveColor,#10b981));
    --warn:var(--neo-warn,var(--sapCriticalColor,#f59e0b));
    --red:var(--sapNegativeColor,#cf222e);
    --brand-soft:color-mix(in srgb,var(--brand) 13%,var(--tile));
    --ok-soft:color-mix(in srgb,var(--ok) 15%,var(--tile));
    --warn-soft:color-mix(in srgb,var(--warn) 16%,var(--tile));
    --red-soft:color-mix(in srgb,var(--red) 14%,var(--tile));
    --hover:color-mix(in srgb,var(--brand) 8%,transparent);
    --glow:var(--neo-glow,color-mix(in srgb,var(--brand) 20%,transparent));
    position:relative;height:100%;display:flex;flex-direction:column;box-sizing:border-box;
    font:13px/1.5 var(--sapFontFamily,system-ui,sans-serif);color:var(--ink);background:var(--surface)}
  .apc *{box-sizing:border-box}
  .apc ui5-icon{color:currentColor}
  .mono{font-family:ui-monospace,Menlo,monospace;font-size:.92em}
  .flow-sp{flex:1}
  /* 顶栏：accent 渐变高光 + 底部渐变细线（Neo 高光条特征） */
  .apc-top{position:relative;height:47px;flex:0 0 auto;display:flex;align-items:center;gap:6px;padding:0 12px;border-bottom:1px solid var(--line-soft);background:linear-gradient(90deg,color-mix(in srgb,var(--brand) 9%,var(--tile)),var(--tile) 55%);overflow-x:auto;overflow-y:hidden;white-space:nowrap}
  .apc-top::after{content:"";position:absolute;left:0;right:0;bottom:-1px;height:1px;background:linear-gradient(90deg,var(--brand),color-mix(in srgb,var(--neo-accent-2,var(--neo-violet,#7c3aed)) 55%,transparent) 42%,transparent 82%)}
  .flow-tb-div{width:1px;height:20px;background:var(--line-soft);flex:0 0 auto}
  .flow-crumb{display:inline-flex;align-items:center;gap:10px;font-size:12.5px;white-space:nowrap}
  .flow-crumb-item{display:inline-flex;align-items:center;gap:3px;white-space:nowrap}
  .flow-crumb-item label{color:var(--muted);font-weight:600}
  /* 按钮 / 输入 / tag */
  .flow-btn{font:inherit;font-size:12.5px;border:1px solid var(--line);background:var(--tile);color:var(--ink);border-radius:8px;padding:6px 12px;cursor:pointer;font-weight:600;transition:all .13s;display:inline-flex;align-items:center;gap:5px;white-space:nowrap}
  .flow-btn:hover{border-color:var(--brand-line);color:var(--brand);background:var(--brand-soft)}
  .flow-btn.primary{background:var(--brand);border-color:var(--brand);color:var(--brand-ink);box-shadow:0 2px 8px var(--glow)}
  .flow-btn.primary:hover{background:color-mix(in srgb,var(--brand) 88%,#000)}
  .flow-btn.danger{color:var(--red);border-color:color-mix(in srgb,var(--red) 42%,var(--line));background:var(--tile)}
  .flow-btn.danger:hover{background:var(--red-soft);border-color:var(--red)}
  .flow-btn[disabled]{opacity:.5;cursor:not-allowed;pointer-events:none}
  .flow-btn.slim{padding:4px 9px;font-size:11.5px}
  .flow-icon-btn{border:1px solid var(--line);background:var(--tile);color:var(--muted);border-radius:8px;width:28px;height:28px;cursor:pointer;display:grid;place-items:center;transition:all .13s}
  .flow-icon-btn:hover{color:var(--brand);border-color:var(--brand-line);background:var(--brand-soft)}
  .flow-input{font:inherit;font-size:12px;border:1px solid var(--line);border-radius:7px;padding:0 8px;background:var(--tile);color:var(--ink);height:28px;transition:border-color .13s;min-width:0}
  .flow-input:focus{outline:none;border-color:var(--brand-line);box-shadow:0 0 0 3px var(--brand-soft)}
  .flow-tag{display:inline-flex;align-items:center;height:17px;padding:0 6px;border-radius:9px;font-size:10.5px;font-weight:700;line-height:1;background:color-mix(in srgb,var(--muted) 14%,var(--tile));color:var(--muted);border:1px solid var(--line-soft);white-space:nowrap}
  .flow-tag.brand{background:var(--brand-soft);color:var(--brand);border-color:var(--brand-line)}
  .flow-tag.warn{background:var(--warn-soft);color:var(--warn);border-color:color-mix(in srgb,var(--warn) 40%,var(--line))}
  /* 主体两栏 */
  .apc-body{flex:1;display:flex;min-height:0}
  .apc-canvas-wrap{flex:1;position:relative;min-width:0;background:var(--surface)}
  .apc-canvas{position:absolute;inset:0}
  .apc-autofit{position:absolute;left:10px;top:8px;z-index:3;display:inline-flex;align-items:center;height:20px;padding:0 9px;border-radius:10px;font-size:10.5px;font-weight:700;background:var(--warn-soft);color:var(--warn);border:1px solid color-mix(in srgb,var(--warn) 40%,var(--line));pointer-events:none}
  .apw-cov-legend{position:absolute;right:10px;top:8px;display:flex;gap:6px;z-index:3;pointer-events:none}
  .apw-cov{display:inline-flex;align-items:center;height:17px;padding:0 6px;border-radius:9px;font-size:10px;font-weight:700;line-height:1;white-space:nowrap}
  .apw-cov-legend .apw-cov{pointer-events:none}
  .apw-cov.ok{background:color-mix(in srgb,var(--muted) 16%,var(--tile));color:var(--ink)}
  .apw-cov.self{background:var(--brand);color:var(--brand-ink);box-shadow:0 1px 6px var(--glow)}
  .apw-cov.miss{background:var(--red);color:var(--brand-ink)}
  /* 画布换肤（bpmn-js SVG 硬编码黑白，不吃 --sap*）：随 data-theme 翻。
     dark：形状描边/文字用 --ink、首子元素填充用面板底色、连线 stroke 用 --ink 且 fill:none；
     light：仅把纯黑描边软化为 --ink（主题文字色），其余保持 bpmn 原生。口径对齐 design-workbench。 */
  .apc[data-theme="dark"] .apc-canvas .djs-container{background:var(--surface)}
  .apc[data-theme="dark"] .apc-canvas .djs-visual > :is(rect,circle,ellipse,polygon,path){stroke:var(--ink) !important}
  .apc[data-theme="dark"] .apc-canvas .djs-shape .djs-visual > :is(rect,circle,ellipse,polygon,path):first-child{fill:var(--tile) !important}
  .apc[data-theme="dark"] .apc-canvas .djs-connection .djs-visual > path{fill:none !important}
  .apc[data-theme="dark"] .apc-canvas .djs-visual text,
  .apc[data-theme="dark"] .apc-canvas .djs-label,
  .apc[data-theme="dark"] .apc-canvas text.djs-label{fill:var(--ink) !important;stroke:none !important}
  .apc[data-theme="light"] .apc-canvas .djs-visual > :is(rect,circle,ellipse,polygon,path){stroke:var(--ink)}
  .apc[data-theme="light"] .apc-canvas .djs-connection .djs-visual > path{stroke:var(--ink);fill:none}
  .apc[data-theme="light"] .apc-canvas .djs-visual text{fill:var(--ink)}
  /* 只读画布：隐藏 bpmn-js 编辑工具（palette / 选中节点的 context pad / 双击改名输入框）。
     display 须 !important：bundle 自带 .djs-context-pad.open{display:block} 同特异性且注入在后会反压。 */
  .apc-canvas .djs-palette,
  .apc-canvas .djs-context-pad,
  .apc-canvas .djs-direct-editing-content{display:none!important}
  /* 右侧属性面板：accent 渐变头 + 强光分隔 */
  .apc-prop{flex:0 0 336px;border-left:1px solid var(--line-soft);background:var(--tile);display:flex;flex-direction:column;overflow:hidden}
  .apc-prop-head{position:relative;flex:0 0 auto;display:flex;align-items:center;justify-content:space-between;gap:8px;padding:12px 14px 11px;border-bottom:1px solid var(--line-soft);background:linear-gradient(90deg,color-mix(in srgb,var(--brand) 9%,var(--header)),var(--header) 65%)}
  .apc-prop-head::after{content:"";position:absolute;left:0;right:0;bottom:-1px;height:1px;background:linear-gradient(90deg,var(--brand),color-mix(in srgb,var(--neo-accent-2,var(--neo-violet,#7c3aed)) 55%,transparent) 45%,transparent 85%)}
  .apc-prop-head b{display:block;font-size:13px}
  .apc-prop-head span{display:block;font-size:11px;color:var(--muted);font-family:ui-monospace,Menlo,monospace}
  .apw-form{flex:1;overflow:auto;padding:12px;display:flex;flex-direction:column;gap:12px}
  /* 分组标题：accent 左侧强光条（Neo inset 特征） */
  .apw-group-title{margin:12px 0 4px;padding:2px 0 4px 8px;border-bottom:1px solid var(--line-soft);border-left:3px solid var(--brand);font-weight:700;font-size:12px;color:var(--brand);font-family:ui-monospace,Menlo,monospace;letter-spacing:.04em}
  .apw-group-title:first-child{margin-top:0}
  .apw-empty{margin:auto;text-align:center;color:var(--muted);font-size:12.5px;padding:24px;display:flex;flex-direction:column;align-items:center;gap:6px}
  .apw-empty.small{padding:10px 14px;border-top:1px solid var(--line-soft);font-size:11.5px;flex:0 0 auto;margin:0;display:block;text-align:left}
  .apw-hint-pad{padding:14px;font-size:12px;color:var(--muted)}
  .apw-inherit{display:flex;gap:9px;align-items:flex-start;padding:10px;border:1px solid var(--line-soft);border-radius:9px;background:var(--header);cursor:pointer;transition:all .13s}
  .apw-inherit.on{background:var(--brand-soft);border-color:var(--brand-line)}
  .apw-inherit input{margin-top:2px;accent-color:var(--brand)}
  .apw-inherit-txt b{display:block;font-size:12.5px}
  .apw-inherit-txt small{display:block;color:var(--muted);font-size:11px;margin-top:2px;line-height:1.45}
  .flow-field{display:flex;flex-direction:column;gap:5px}
  .flow-field>label{font-size:11.5px;font-weight:700;color:var(--muted);letter-spacing:.03em}
  .apw-hint{font-size:11px;color:var(--muted)}
  .apw-hint code{font-family:ui-monospace,Menlo,monospace;background:color-mix(in srgb,var(--brand) 8%,var(--tile));border-radius:4px;padding:0 3px}
  .apw-seg{display:flex;flex-wrap:wrap;gap:4px}
  .apw-seg-btn{font:inherit;font-size:11.5px;border:1px solid var(--line);background:var(--tile);color:var(--ink);border-radius:7px;padding:5px 10px;cursor:pointer;transition:all .13s}
  .apw-seg-btn:hover{border-color:var(--brand-line);color:var(--brand)}
  .apw-seg-btn.on{background:var(--brand);border-color:var(--brand);color:var(--brand-ink);font-weight:700;box-shadow:0 1px 6px var(--glow)}
  .apw-grid2{display:grid;grid-template-columns:1fr 1fr;gap:10px}
  .apw-obj-box{border:1px solid var(--line-soft);border-radius:9px;padding:8px;background:var(--tile);display:flex;flex-direction:column;gap:7px}
  .apw-chips{display:flex;flex-wrap:wrap;gap:4px}
  .apw-chip{display:inline-flex;align-items:center;gap:4px;border:1px solid var(--brand-line);background:var(--brand-soft);border-radius:7px;padding:2px 4px 2px 7px;font-size:11px}
  .apw-chip em{font-style:normal;font-weight:700;color:var(--brand)}
  .apw-chip code{font-family:ui-monospace,Menlo,monospace;color:var(--ink);max-width:180px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .apw-chip-x{border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:13px;line-height:1;padding:0 3px;border-radius:4px}
  .apw-chip-x:hover{color:var(--red);background:var(--red-soft)}
  .apw-obj-add{display:flex;gap:5px;flex-wrap:wrap}
  /* ui5-select（对象类型/目录下拉）宽度 */
  .apw-sel{width:150px;flex:0 0 auto}
  .apw-sel-dir{flex:1 1 130px !important;width:auto !important}
  .apw-obj-add select.flow-input.slim{max-width:150px}
  /* coverage 清单 */
  .apw-cov-list{flex:1;overflow:auto;padding:8px;display:flex;flex-direction:column;gap:3px}
  .apw-cov-item{display:flex;align-items:center;gap:8px;width:100%;border:1px solid var(--line-soft);background:var(--tile);border-radius:9px;padding:7px 10px;cursor:pointer;font:inherit;text-align:left;transition:all .13s}
  .apw-cov-item:hover{border-color:var(--brand-line);background:var(--brand-soft)}
  .apw-cov-name{display:flex;flex-direction:column;min-width:0;flex:1}
  .apw-cov-name b{font-size:12.5px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  .apw-cov-name small{color:var(--muted);font-family:ui-monospace,Menlo,monospace;font-size:10px}
  .apw-cov-sum{font-size:11px;color:var(--muted);max-width:40%;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  /* 对话框（页内浮层） */
  .apc-dlg{position:absolute;inset:0;pointer-events:none;z-index:20}
  .apw-mask{position:absolute;inset:0;background:color-mix(in srgb,var(--ink) 32%,transparent);display:grid;place-items:center;padding:16px;pointer-events:auto}
  .apw-dialog{width:min(640px,92%);max-height:86%;display:flex;flex-direction:column;background:var(--tile);border:1px solid var(--line);border-radius:12px;box-shadow:0 12px 40px color-mix(in srgb,var(--ink) 30%,transparent),0 0 0 1px color-mix(in srgb,var(--brand) 14%,transparent),0 0 22px var(--glow)}
  .apw-dialog.wide{width:min(860px,94%)}
  .apw-dialog-narrow{width:min(430px,92%)}
  .apw-dialog-head{display:flex;align-items:center;justify-content:space-between;padding:12px 14px;border-bottom:1px solid var(--line-soft)}
  .apw-dialog-head b{font-size:13.5px}
  .apw-dialog-body{flex:1;overflow:auto;padding:12px 14px}
  .apw-dialog-foot{display:flex;justify-content:flex-end;gap:8px;padding:12px 14px;border-top:1px solid var(--line-soft)}
  .apw-table{width:100%;border-collapse:collapse;font-size:12px}
  .apw-table th{text-align:left;padding:6px 8px;background:var(--header);color:var(--muted);font-size:11px;border-bottom:1px solid var(--line-soft);position:sticky;top:0}
  .apw-table td{padding:6px 8px;border-bottom:1px solid var(--line-soft);vertical-align:top}
  .apw-table tr.cur td{background:var(--brand-soft)}
  .apw-table td small{display:block;color:var(--muted);font-family:ui-monospace,Menlo,monospace;font-size:10px}
  .apw-table td.apw-note{max-width:260px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  `
}

// ————————————————————— 门户壳 export default —————————————————————
// 单 content view（顶栏 + 画布 + 页内右栏）；configure 组件壳契约同其余 flow 页；__state 仅供调试/自动化。
export { configure, state as __state }
export default {
  defaultView: 'content',
  views: {
    async content (ctx) { return mount(ctx, 'content') },
  },
}
