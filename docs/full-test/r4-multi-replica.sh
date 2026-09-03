#!/bin/bash
# R4 双副本集成 E2E（方案 §六.7 矩阵 A-E，技术债 008 收口验收）。
#
# 起服：同库/同 Redis/异 port 双副本（A=8091 / B=8096，均基于 flow-server-dev.toml，
# SERVER__PORT env 覆盖）；B 第二段切「无 [redis] + def_cache_ttl_secs=2」临时 toml
# 重启（场景 A 轮询兜底）。开头 pkill 旧 flow-server，trap 退出清理两副本。
#
# 场景矩阵：
#   A  跨副本定义即时生效（pubsub）+ 轮询兜底收敛（B 无 Redis 纯轮询模式 ≤6s）
#   B  在跑实例 pin 版本推进终态（R4.1 回归，双副本形态）
#   C  SSE 票据跨副本核销（A 签票 → B 连接）+ 事件转发（A 端恰一份 + B 端收到）
#   D  协同 seq 全局单调（跨副本 INCR）+ presence 全集群互见
#   E  双副本并发 complete 同一任务 → 一个 200 一个 409（CAS 回归）
#
# 前置：target/debug/cmx-flow-server 已构建；dev 库/Redis 可达；8091/8096 空闲。
# 已声明偏差（方案 §六.7/§七）：「杀 Redis」以「B 切无 Redis toml 重启」等价替代
# （共享 dev Redis 不可杀）；协同 op 转发为 at-most-once（pubsub 传输丢失不解决）。

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=$ROOT/target/debug/cmx-flow-server
DEV_TOML=$ROOT/flow-server-dev.toml
TS=$(date +%s)
PA=8091; PB=8096
BA="http://127.0.0.1:$PA/api/flow"; BB="http://127.0.0.1:$PB/api/flow"
KEY='X-API-Key: cmx_sk_dev_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6'
CT='Content-Type: application/json'
PASS=0; FAIL=0

ok(){ if [ "$1" = "1" ]; then PASS=$((PASS+1)); echo "✓ $2"; else FAIL=$((FAIL+1)); echo "✗ $2  [$(echo "$3" | head -c 200)]"; fi; }
jq_get(){ python3 -c "import json,sys;d=json.load(sys.stdin);print($1)" 2>/dev/null; }

cleanup(){ pkill -f "target/debug/cmx-flow-server" 2>/dev/null; }
trap cleanup EXIT
pkill -f "target/debug/cmx-flow-server" 2>/dev/null; sleep 1

# B 第二段 toml：删 [redis] 段（文件尾段）+ [flow] 段补 def_cache_ttl_secs=2。
sed '/^\[redis\]/,$d' "$DEV_TOML" | sed 's/^\[flow\]$/[flow]\ndef_cache_ttl_secs = 2/' > /tmp/r4mr-b-noredis.toml

wait_up(){ # $1=port $2=tries
  for i in $(seq 1 "${2:-30}"); do
    curl -s -o /dev/null -w '%{http_code}' -m 2 -H "$KEY" "http://127.0.0.1:$1/api/flow/v1/metrics" 2>/dev/null | grep -q 200 && return 0
    sleep 1
  done; return 1
}

start_replica(){ # $1=port $2=logfile $3=toml(可选)
  local cfg="${3:-$DEV_TOML}"
  CONFIG_FILE="$cfg" SERVER__PORT="$1" setsid nohup "$BIN" > "$2" 2>&1 &
  disown
}

# JWT（admin 用户身份，与 dev toml jwt_secret 一致）。
JWT=$(python3 - <<'PYJ'
import hmac, hashlib, base64, json, time
def b64u(b): return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
secret = b"a7k9m2p4x8q1w5e3r6t0y7u2i9o4p1"
h = {"alg":"HS256","typ":"JWT"}; p = {"sub":"admin","tenant":"default","roles":["flow-admin"],"exp":int(time.time())+1200}
s = b64u(json.dumps(h,separators=(",",":")).encode())+"."+b64u(json.dumps(p,separators=(",",":")).encode())
print(s+"."+b64u(hmac.new(secret,s.encode(),hashlib.sha256).digest()))
PYJ
)

# 简单流程 XML（start → t1(admin) → end）。
xml(){ cat <<EOF
<?xml version="1.0" encoding="UTF-8"?><definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL" xmlns:flowable="http://flowable.org/bpmn"><process id="$1" name="$1" isExecutable="true"><startEvent id="start"/><sequenceFlow id="s0" sourceRef="start" targetRef="t1"/><userTask id="t1" name="办" flowable:assignee="admin" flowable:formKey="F1"/><sequenceFlow id="s1" sourceRef="t1" targetRef="done"/><endEvent id="done"/></process></definitions>
EOF
}
publish(){ # $1=base $2=key
  curl -s -X POST "$1/definitions/draft" -H "$CT" -H "$KEY" -d "$(python3 -c "import json,sys;print(json.dumps({'name':sys.argv[1],'bpmnXml':sys.argv[2]}))" "$2" "$(xml "$2")")" >/dev/null
  curl -s -X POST "$1/definitions/publish" -H "$CT" -H "$KEY" -d "{\"key\":\"$2\"}"
}
start_inst(){ curl -s -X POST "$1/instances/start" -H "$CT" -H "$KEY" -H "Authorization: Bearer $JWT" -d "{\"definitionKey\":\"$2\",\"businessKey\":\"$3\",\"variables\":{\"applicant\":\"admin\"}}"; }
first_task(){ # $1=base $2=iid
  curl -s -X POST "$1/tasks/my" -H "$CT" -H "$KEY" -H "Authorization: Bearer $JWT" -d '{"kind":"todo","assignee":"admin"}' | python3 -c "
import json,sys
d=json.load(sys.stdin)['data']['tasks']
t=[x for x in d if x.get('instanceId')=='$2' and not x.get('completed',False)]
print(t[0]['taskId'] if t else '')"
}
complete(){ curl -s -X POST "$1/tasks/complete" -H "$CT" -H "Authorization: Bearer $JWT" -d "{\"taskId\":\"$2\",\"instanceId\":\"$3\"}"; }

echo "===== 起双副本（A=:$PA B=:$PB，Redis 多副本模式）====="
start_replica $PA /tmp/r4mr-a.log; start_replica $PB /tmp/r4mr-b.log
wait_up $PA 40 && echo "A up" || { echo "A 起服失败"; tail -5 /tmp/r4mr-a.log; exit 2; }
wait_up $PB 40 && echo "B up" || { echo "B 起服失败"; tail -5 /tmp/r4mr-b.log; exit 2; }

# ———— 场景 A 第一段：pubsub 即时失效（A 发布 → B start 立即可用） ————
KA="r4mr_a1_$TS"
publish "$BA" "$KA" >/dev/null
R=$(start_inst "$BB" "$KA" "R4MR-A1-$TS")
IID_A=$(echo "$R" | jq_get "d['data']['id']")
ok "$([ -n "$IID_A" ] && [ "$IID_A" != "None" ] && echo 1)" "A① A 发布 → B 立即 start 成功（pubsub 即时生效，iid=${IID_A:0:8}…）" "$R"

# ———— 场景 A 第二段：B 切无 Redis + ttl=2 重启 → 纯轮询兜底 ————
pkill -f "SERVER__PORT=$PB" 2>/dev/null
# pkill -f 按 env 匹配不到进程（env 不在 cmdline），按端口日志重启：杀掉 B（两副本里较新 PID）
BPID=$(pgrep -f "cmx-flow-server" | while read p; do tr '\0' '\n' < /proc/$p/environ 2>/dev/null | grep -q "SERVER__PORT=$PB" && echo $p; done)
[ -n "$BPID" ] && kill -9 $BPID
sleep 1
start_replica $PB /tmp/r4mr-b2.log /tmp/r4mr-b-noredis.toml
wait_up $PB 40 || { echo "B2 起服失败"; tail -5 /tmp/r4mr-b2.log; exit 2; }
KB="r4mr_a2_$TS"
publish "$BA" "$KB" >/dev/null   # A 仍是 Redis 模式；B 只能靠指纹轮询发现
GOT=""
for i in $(seq 1 6); do
  R=$(start_inst "$BB" "$KB" "R4MR-A2-$TS"); echo "$R" | grep -q '"id"' && { GOT=1; break; }; sleep 1
done
ok "$([ "$GOT" = "1" ] && echo 1)" "A② B 无 Redis 纯轮询 ≤6s 收敛后 start 成功" "$R"

# ———— 场景 B：pin 版本推进终态（B2 上起 v1，A 发 v2，B2 按 v1 办结） ————
KB2="r4mr_b_$TS"
publish "$BA" "$KB2" >/dev/null; sleep 3   # B 轮询装载窗口
R=$(start_inst "$BB" "$KB2" "R4MR-B-$TS"); IID_B=$(echo "$R" | jq_get "d['data']['id']")
TID=$(first_task "$BB" "$IID_B")
[ -z "$TID" ] && { sleep 3; TID=$(first_task "$BB" "$IID_B"); }
ok "$([ -n "$TID" ] && echo 1)" "B① 跨副本 start + 取待办（B 端 pin 冻结）" "$R"
# A 发 v2（改 formKey F2，图不变——避免 v1 图任务被 v2 图顶掉）
python3 - <<PYEOF
import subprocess, json
xml = """$(xml "$KB2")""".replace('formKey="F1"','formKey="F2"')
subprocess.run(['curl','-s','-X','POST','$BA/definitions/draft','-H','$CT','-H','$KEY','-d',json.dumps({'name':'$KB2','bpmnXml':xml})],capture_output=True)
PYEOF
curl -s -X POST "$BA/definitions/publish" -H "$CT" -H "$KEY" -d "{\"key\":\"$KB2\"}" >/dev/null
R=$(complete "$BB" "$TID" "$IID_B")
ST=$(curl -s -X POST "$BB/instances/detail" -H "$CT" -H "$KEY" -d "{\"id\":\"$IID_B\"}" | jq_get "d['data']['state']")
ok "$([ "$ST" = "COMPLETED" ] && echo 1)" "B② B 按 pin 推进终态（发新版不扰动，state=$ST）" "$R"

# ———— 场景 C：票据跨副本核销 + 事件转发 ————
# B 切回 Redis 模式（事件转发需要双 Redis 副本）。
BPID=$(pgrep -f "cmx-flow-server" | while read p; do tr '\0' '\n' < /proc/$p/environ 2>/dev/null | grep -q "SERVER__PORT=$PB" && echo $p; done)
[ -n "$BPID" ] && kill -9 $BPID; sleep 1
start_replica $PB /tmp/r4mr-b3.log
wait_up $PB 40 || { echo "B3 起服失败"; exit 2; }
# C① A 签票据 → B 连接成功（自包含 JWT 任意副本核销）。SSE keep-alive 首帧 15s，
# 短窗口内以 HTTP 状态码判定连接成功（curl --max-time 自身超时仍输出 -w；不能用
# timeout 外杀——信号杀死 curl 不输出 -w）。
TK=$(curl -s -X POST "$BA/v1/sse/ticket" -H "Authorization: Bearer $JWT" | jq_get "d['data']['ticket']")
TKQ=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TK'))")
SSE_CODE=$(curl -sN -m 4 -o /dev/null -w '%{http_code}' "$BB/v1/events?ticket=$TKQ" 2>/dev/null)
ok "$([ "$SSE_CODE" = "200" ] && echo 1)" "C① A 签票据 → B SSE 连接成功（跨副本核销，http=$SSE_CODE）" "${TK:0:40}"
# C② 事件转发：A 端订阅者恰一份 + B 端收到（同一实例事件）。
KA3="r4mr_c_$TS"; publish "$BA" "$KA3" >/dev/null; sleep 3
TKA=$(curl -s -X POST "$BA/v1/sse/ticket" -H "Authorization: Bearer $JWT" | jq_get "d['data']['ticket']")
TKB=$(curl -s -X POST "$BA/v1/sse/ticket" -H "Authorization: Bearer $JWT" | jq_get "d['data']['ticket']")
(timeout 8 curl -sN "$BA/v1/events?ticket=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TKA'))")" > /tmp/r4mr-sse-a.out 2>/dev/null) &
(timeout 8 curl -sN "$BB/v1/events?ticket=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TKB'))")" > /tmp/r4mr-sse-b.out 2>/dev/null) &
sleep 1
R=$(start_inst "$BA" "$KA3" "R4MR-C-$TS"); IID_C=$(echo "$R" | jq_get "d['data']['id']")
sleep 6
# 每条事件在输出中出现两行（event: 行 + data 行）——只数 event: 行（= 事件条数）。
CA=$(grep -c "^event: instance.started" /tmp/r4mr-sse-a.out 2>/dev/null)
CB=$(grep -c "^event: instance.started" /tmp/r4mr-sse-b.out 2>/dev/null)
ok "$([ "$CA" = "1" ] && echo 1)" "C②a 发布方 A 端 SSE 恰一份（src 去重，实得 $CA）" "$(head -c 150 /tmp/r4mr-sse-a.out)"
ok "$([ "$CB" = "1" ] && echo 1)" "C②b 远端 B 端 SSE 收到（跨副本转发，实得 $CB）" "$(head -c 150 /tmp/r4mr-sse-b.out)"

# ———— 场景 D：协同 seq 全局单调 + presence 互见 ————
KD="r4mr_d_$TS"
RA=$(curl -s -X POST "$BA/v1/design/presence/join" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sa\",\"user\":\"alice\"}")
RB=$(curl -s -X POST "$BB/v1/design/presence/join" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sb\",\"user\":\"bob\"}")
SA=$(curl -s -X POST "$BA/v1/design/op" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sa\",\"op\":\"updateProperties\",\"elementId\":\"n1\",\"props\":{}}" | jq_get "d['data']['seq']")
SB=$(curl -s -X POST "$BB/v1/design/op" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sb\",\"op\":\"updateProperties\",\"elementId\":\"n2\",\"props\":{}}" | jq_get "d['data']['seq']")
ok "$([ -n "$SA" ] && [ -n "$SB" ] && [ "$SB" = "$((SA+1))" ] && echo 1)" "D① 跨副本 seq 全局单调（A=$SA → B=$SB）" "$RA|$RB"
PC=$(python3 - <<PYEOF
import socket, time
s = socket.create_connection(('192.168.1.14', 6379), timeout=5)
def cmd(*a):
    r = b'*' + str(len(a)).encode() + b'\r\n'
    for x in a: r += b'\$' + str(len(x)).encode() + b'\r\n' + x + b'\r\n'
    s.sendall(r); time.sleep(0.3); return s.recv(8192)
cmd(b'SELECT', b'15')
print(cmd(b'HGETALL', ('cmx:flow:collab:presence:default:$KD').encode()).count(b'sessionId'))
PYEOF
)
ok "$([ "$PC" = "2" ] && echo 1)" "D② presence 全集群互见（HASH 含两会话，实得 $PC）" ""
curl -s -X POST "$BA/v1/design/presence/leave" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sa\"}" >/dev/null
curl -s -X POST "$BB/v1/design/presence/leave" -H "$CT" -H "$KEY" -d "{\"defKey\":\"$KD\",\"sessionId\":\"sb\"}" >/dev/null

# ———— 场景 E：并发 complete → 一个 200 一个 409 ————
KE="r4mr_e_$TS"; publish "$BA" "$KE" >/dev/null; sleep 3
R=$(start_inst "$BB" "$KE" "R4MR-E-$TS"); IID_E=$(echo "$R" | jq_get "d['data']['id']")
TID=$(first_task "$BB" "$IID_E")
[ -z "$TID" ] && { sleep 3; TID=$(first_task "$BB" "$IID_E"); }
# 并发双副本同时 complete（输出落文件——子 shell 赋值不回传）；409 = CAS 冲突信封。
(complete "$BA" "$TID" "$IID_E" > /tmp/r4mr-e-a.out) &
complete "$BB" "$TID" "$IID_E" > /tmp/r4mr-e-b.out
wait
CA_E=$(grep -o '"code":[0-9]*' /tmp/r4mr-e-a.out | head -1)
CB_E=$(grep -o '"code":[0-9]*' /tmp/r4mr-e-b.out | head -1)
ONE_OK=$(python3 -c "
a='$CA_E'=='\"code\":0'; b='$CB_E'=='\"code\":0'
print(1 if (a != b) else 0)")
ok "$([ "$ONE_OK" = "1" ] && echo 1)" "E 双副本并发 complete 恰一个成功（A=$CA_E B=$CB_E）" "$(head -c 120 /tmp/r4mr-e-a.out)|$(head -c 120 /tmp/r4mr-e-b.out)"

echo
echo "===== R4 双副本 E2E 结果: PASS=$PASS FAIL=$FAIL ====="
exit $([ "$FAIL" = "0" ] && echo 0 || echo 1)
