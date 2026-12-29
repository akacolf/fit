# shown
# The branch `experiment` has several commits. Bring only the changes of the one called "Fix the
# typo" to the branch main.
setup() {
  git checkout -qb experiment; put wild.txt wild; new_commit "Try something"
  put b.txt fixed; new_commit "Fix the typo"; put wild.txt wilder; new_commit "Try more"
  git checkout -q main
}
solve() { fit spawn typo && cd "$(ws typo)" && fit pick experiment~1 && fit land -m "Fix the typo"; }
solve_git() { git cherry-pick experiment~1 >/dev/null; }
check() { holds main b.txt fixed && lacks main wild.txt; }
