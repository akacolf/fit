# shown
# The branch `serach` has a typo in its name. It should be called `search`.
setup() { git branch serach; }
solve() { fit branch serach --rename search; }
solve_git() { git branch -m serach search; }
check() { git -C "$REPO" rev-parse -q --verify search >/dev/null && ! git -C "$REPO" rev-parse -q --verify serach >/dev/null; }
