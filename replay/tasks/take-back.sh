# held back
# The commit "Add cache" on the branch main causes trouble. Take back what it changed, without
# removing it or a later commit from the history.
setup() {
  put cache.txt cache; put b.txt cached; new_commit "Add cache"
  put c.txt c; new_commit "Add c"
}
solve() { fit spawn back && cd "$(ws back)" && fit revert main~1 && fit land -m "Take back the cache"; }
solve_git() { git revert --no-edit main~1 >/dev/null; }
check() { lacks main cache.txt && holds main b.txt b && holds main c.txt c && test "$(commits main)" = 4; }
