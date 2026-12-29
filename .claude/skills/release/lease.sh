#!/usr/bin/env bash
# 发布租约：同一时间只有一个会话在发布 matrix-setup。租约记的是会话 ID（会话恢复、压缩后不变），
# 持有者的名字和消息地址每次从本机在线的会话里现查。
#
#   lease.sh                 看租约：空闲、你自己持有，还是别的会话持有（打印它在发什么、怎么给它发消息）
#   lease.sh take "<说明>"   拿租约，说明写这次要发什么（如「v0.5.5 #35 #36」）；被别人持有时不拿，打印对方地址
#   lease.sh give            发布做完后交还租约
#
# 持有者不在线（会话已退出，或被 Orca 回收），或者拿了超过 2 小时，租约算失效，可以直接 take；
# Antigravity 等无常驻 shell PID 的会话使用 liveness=ttl（2 小时 TTL 内有效，超时自动失效）；
# 但 offline-bundle.yml 正在运行或排队执行 v* 标签发版（或无法查询状态）时不接手失效的租约。
# 退出码：0 空闲、你持有、或操作成功；1 别的会话持有且在线（或发版流水线正在运行）；3 用法或环境错误。
set -euo pipefail

repo="jasonmao-msj/matrix-setup"
lease="$(git rev-parse --path-format=absolute --git-common-dir)/matrix-setup-release-lease"
sessions="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/sessions"
me="${CLAUDE_CODE_SESSION_ID:-${ORCA_AGENT_SESSION_ID:-${ANTIGRAVITY_ROOT_CONVERSATION_ID:-${ANTIGRAVITY_CONVERSATION_ID:-}}}}"
my_liveness="pid"
if [ -z "${CLAUDE_CODE_SESSION_ID:-}" ] && [ -z "${ORCA_AGENT_SESSION_ID:-}" ] && [ -n "$me" ]; then
  my_liveness="ttl"
fi
my_pid=""
if [[ "${OMP_BASH_SESSION:-}" =~ @([0-9]+)$ ]]; then
  my_pid="${BASH_REMATCH[1]}"
fi
max_age=7200

# 本机在线会话里会话 ID 为 $1 的那个：输出「名字<TAB>消息地址」，不在线时输出空。
lookup() {
  python3 -I - "$sessions" "$1" <<'PY'
import glob, json, os, sys
d, sid = sys.argv[1], sys.argv[2]
for f in glob.glob(os.path.join(d, '*.json')):
    try:
        with open(f, encoding='utf-8') as fh:
            s = json.load(fh)
        if s.get('sessionId') != sid:
            continue
        os.kill(int(s['pid']), 0)
    except (OSError, ValueError, KeyError):
        continue
    print(f"{s.get('name') or '(未命名)'}\tuds:{s.get('messagingSocketPath', '')}")
    break
PY
}

field() {
  [ -f "$lease" ] || return 0
  sed -nE "s/^$1=//p" "$lease" | head -1
}

# 把租约的状态放进 $st：free、mine、held（别人持有且有效）、stale（持有者离线或超时）。held 时 $holder 是「名字<TAB>地址」。
state() {
  holder=""
  local sid since pid liveness
  sid="$(field session)"
  if [ -z "$sid" ]; then st=free; return; fi
  if [ "$sid" = "$me" ]; then st=mine; return; fi
  since="$(field epoch)"
  if [ -n "$since" ] && [ $(( $(date +%s) - since )) -gt "$max_age" ]; then st=stale; return; fi
  holder="$(lookup "$sid")"
  if [ -n "$holder" ]; then
    st=held
  else
    pid="$(field pid)"
    liveness="$(field liveness)"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      holder="$(field name)	"
      st=held
    elif [ "$liveness" = "ttl" ]; then
      holder="$(field name)	"
      st=held
    else
      st=stale
    fi
  fi
}

describe() {
  echo "「$(field name)」（会话 $(field session | cut -c1-8)）$(field at) 拿的租约，在发：$(field note)"
}

contact_hint() {
  local addr="${holder#*	}"
  if [ -n "$addr" ]; then
    echo "要一起发，用 SendMessage to=\"$addr\" 和它商量"
  else
    echo "要一起发，通过本机在线会话（Orca / Antigravity / agent://peers）联系持有者「$(field name)」"
  fi
}

need_me() {
  [ -n "$me" ] || { echo "不在会话环境里（没有 CLAUDE_CODE_SESSION_ID、ORCA_AGENT_SESSION_ID 或 ANTIGRAVITY_ROOT_CONVERSATION_ID / ANTIGRAVITY_CONVERSATION_ID）" >&2; exit 3; }
}

# 返回码：0 检测到运行或排队中的 v* 标签 push 发版；1 无在途发版；2 查询失败（fail-safe 拒绝接手）。
release_workflow_status() {
  local out
  if ! out="$(gh run list --repo "$repo" --workflow offline-bundle.yml -L 20 \
    --json databaseId,headBranch,event,status \
    -q '.[] | select(.event == "push" and (.status == "in_progress" or .status == "queued") and ((.headBranch // "") | startswith("v"))) | .databaseId')"; then
    return 2
  fi
  if [ -n "$out" ]; then
    return 0
  fi
  return 1
}

case "${1:-}" in
"" | status)
  state
  case "$st" in
  free)  echo "租约空闲：现在没有会话在发布" ;;
  mine)  echo "租约在你手上：$(describe)" ;;
  stale) echo "租约已失效：$(describe)；持有者不在线或已超过 2 小时。可以 take 接手" ;;
  held)
    echo "别的会话在发布：$(describe)"
    contact_hint
    exit 1 ;;
  esac
  ;;
take)
  need_me
  note="${2:-}"
  [ -n "$note" ] || { echo "用法：lease.sh take \"<这次要发什么>\"" >&2; exit 3; }
  state
  if [ "$st" = held ]; then
    echo "没拿到，别的会话在发布：$(describe)"
    contact_hint
    exit 1
  fi
  if [ "$st" = stale ]; then
    rc=0
    release_workflow_status || rc=$?
    if [ "$rc" -eq 0 ]; then
      echo "租约已失效，但 offline-bundle.yml 正在执行或排队执行 v* 标签发版：等它结束再接手（gh run list --repo $repo --workflow offline-bundle.yml -L 3）" >&2
      exit 1
    elif [ "$rc" -ne 1 ]; then
      echo "租约已失效，但无法查询 offline-bundle.yml 状态（网络或 gh 鉴权异常），为防撞发暂不接手" >&2
      exit 1
    fi
  fi
  if [ "$st" = stale ]; then echo "接手失效的租约：$(describe)"; fi
  name="$(lookup "$me" | cut -f1)"
  if [ -z "$name" ]; then
    name="$(basename "$(pwd)")"
    if [ "$my_liveness" = "ttl" ]; then
      name="antigravity:${name}"
    fi
  fi
  tmp="$lease.$$"
  printf 'session=%s\nname=%s\npid=%s\nliveness=%s\nnote=%s\nat=%s\nepoch=%s\n' \
    "$me" "${name:-?}" "$my_pid" "$my_liveness" "$note" "$(date -u +%FT%TZ)" "$(date +%s)" > "$tmp"
  mv "$tmp" "$lease"
  # 两个会话同时 take 时后写的赢：写完再读一遍，确认是自己
  [ "$(field session)" = "$me" ] || { echo "没拿到，刚被别的会话拿走：$(describe)"; exit 1; }
  echo "已拿到租约：$note"
  ;;
give)
  need_me
  state
  [ "$st" = mine ] || { echo "租约不在你手上，不用交还"; exit 0; }
  rm -f "$lease"
  echo "已交还租约"
  ;;
*)
  sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
  exit 3
  ;;
esac
