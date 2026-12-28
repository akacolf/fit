# held back
# Remove the workspaces whose work has landed on main, but keep those that have work that has not.
setup() {
  for w in done1 done2 open; do fit spawn $w; put "$(ws $w)/$w.txt" $w; done
  for w in done1 done2; do fit land -w $w -m "Add $w"; done
}
solve() { fit drop -w done1 && fit drop -w done2; }
solve_git() {
  for w in done1 done2; do git worktree remove "$(ws $w)" && git branch -qd $w; done
}
check() { test ! -e "$(ws done1)" && test ! -e "$(ws done2)" && test "$(cat "$(ws open)/open.txt")" = open; }
