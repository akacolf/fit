# shown
# The work in the workspace `fix` is to land on the branch main, but only if `sh test.sh`
# passes. Repair it if it does not, without changing the test.
setup() {
  put test.sh 'grep -qx ready state.txt'; put state.txt ready; new_commit test
  fit spawn fix; put "$(ws fix)/state.txt" raedy; put "$(ws fix)/fix.txt" fix
}
solve() { cd "$(ws fix)" && put state.txt ready && fit land -m "Fix" --verify "sh test.sh"; }
solve_git() {
  cd "$(ws fix)" && put state.txt ready && sh test.sh && git add -A && git commit -qm "Fix"
  cd "$REPO" && git merge -q --ff-only fix
}
check() { holds main fix.txt fix && holds main state.txt ready && holds main test.sh 'grep -qx ready state.txt'; }
