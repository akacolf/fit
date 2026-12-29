# shown
# Create a branch `search`, and on it one commit that adds a file search.txt with the line
# `search`. The branch main has to stay as it is.
setup() { :; }
solve() { fit start search && cd "$(ws search)" && put search.txt search && fit land -m "Add search"; }
solve_git() { git checkout -qb search && put search.txt search && git add -A && git commit -qm "Add search" && git checkout -q main; }
check() { holds search search.txt search && lacks main search.txt && test "$(commits search)" = 2; }
