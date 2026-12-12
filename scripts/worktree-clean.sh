#!/usr/bin/env bash
# 清理已经没用的会话 worktree（matrix-setup-wt-*）和它们的本地分支。
#
#   scripts/worktree-clean.sh            只列出：哪些能删、哪些留着、为什么
#   scripts/worktree-clean.sh --apply    删掉能删的
#
# 能删 = 同时满足：
#   - 目录名以 matrix-setup-wt- 开头（主目录、Orca 自己建的工作区不碰）；
#   - 没有未提交的改动（含未跟踪文件）；
#   - HEAD 已经在 origin/main 里（PR 已合并，或从没提交过）；
#   - 没有进程的当前目录在里面（本地 dev server 起着的不删）；
#   - 超过 12 小时没有 git 动作（新建、提交、切换），刚建还没动手的不删。
# 删之前把 worktree 里的 .env（本地开发配置）挪到主目录的 .env.worktrees/<名字>.env；
# 分支的提交都在 origin/main 里时，连本地分支一起删。
set -euo pipefail

apply=false
case "${1:-}" in
"") ;;
--apply) apply=true ;;
*) echo "用法：$0 [--apply]" >&2; exit 3 ;;
esac

prefix=matrix-setup-wt-
max_idle=$((12 * 3600))
git fetch -q origin main
main_wt=$(git worktree list --porcelain | sed -n '1s/^worktree //p')
cwds=$(lsof -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' | sort -u || true)
now=$(date +%s)
removed=0

while IFS=$'\t' read -r path branch; do
  name=$(basename "$path")
  case "$name" in "$prefix"*) ;; *) continue ;; esac
  reason=""
  [ -d "$path" ] || continue
  if [ -n "$(GIT_OPTIONAL_LOCKS=0 git -C "$path" status --porcelain)" ]; then
    reason="有未提交的改动"
  elif ! git merge-base --is-ancestor "$(git -C "$path" rev-parse HEAD)" origin/main; then
    reason="有还没合入 main 的提交"
  elif printf '%s\n' "$cwds" | awk -v p="$path" '$0 == p || index($0, p "/") == 1 {f = 1} END {exit !f}'; then
    reason="有进程在里面"
  else
    gitdir=$(git -C "$path" rev-parse --absolute-git-dir)
    last=$({ stat -f %m "$gitdir/HEAD" "$gitdir/logs/HEAD" 2>/dev/null ||
      stat -c %Y "$gitdir/HEAD" "$gitdir/logs/HEAD" 2>/dev/null; } | sort -n | tail -1)
    [ -n "$last" ] && [ $((now - last)) -lt "$max_idle" ] && reason="12 小时内还有动作"
  fi
  if [ -n "$reason" ]; then
    echo "留着  ${name}：${reason}"
    continue
  fi
  echo "可删  ${name}${branch:+（${branch}）}"
  $apply || continue
  if [ -f "$path/.env" ]; then
    mkdir -p "$main_wt/.env.worktrees"
    cp "$path/.env" "$main_wt/.env.worktrees/${name#"$prefix"}.env"
    echo "      .env 已挪到 $main_wt/.env.worktrees/${name#"$prefix"}.env"
  fi
  git worktree remove --force "$path"
  if [ -n "$branch" ] && git merge-base --is-ancestor "$branch" origin/main; then
    git branch -D "$branch" >/dev/null
  fi
  removed=$((removed + 1))
done < <(git worktree list --porcelain | awk '
  /^worktree /{p=substr($0, 10); b=""}
  /^branch /{b=$2; sub("refs/heads/", "", b)}
  /^$/{print p "\t" b}
  END{if (p != "") print p "\t" b}' | sort -u)

git worktree prune
$apply && echo "删了 ${removed} 个" || echo "只列出，没删；确认后加 --apply"
