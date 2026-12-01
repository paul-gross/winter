#!/bin/sh
# handler fixture: handler.sh <stage> <action> [fail]
here=$(pwd)
tree=absent
[ -d "$WINTER_WORKSPACE_DIR/${WINTER_ENV:-none}/api" ] && tree=present
line="$1 $2 env=${WINTER_ENV-unset} pwd=$here worktree=$tree"
echo "$line"
printf '%s\n' "$line" >> "$WINTER_WORKSPACE_DIR/handler.log"
[ "$3" = fail ] && exit 3
exit 0
