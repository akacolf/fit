# shown
# In the workspace `mixed`, the new file ready.txt is finished, but the changes to a.txt are not.
# Get only ready.txt onto the branch main, and lose nothing of the rest.
setup() { fit spawn mixed; put "$(ws mixed)/ready.txt" ready; echo unfinished >> "$(ws mixed)/a.txt"; }
solve() {
  fit checkpoint -w mixed; id=$(git rev-parse refs/fit/ws/mixed)
  fit spawn part && cd "$(ws part)" && fit restore ready.txt --from "$id" && fit land -m "Add ready"
}
solve_git() {
  cd "$(ws mixed)" && git add ready.txt && git commit -qm "Add ready"
  cd "$REPO" && git merge -q --ff-only mixed
}
check() {
  holds main ready.txt ready || return 1
  ! git -C "$REPO" show main:a.txt | grep -q unfinished || return 1
  grep -q unfinished "$(ws mixed)/a.txt"
}
