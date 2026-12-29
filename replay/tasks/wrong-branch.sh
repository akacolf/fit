# held back
# The newest commit on the branch main was meant for a new branch `feature`. Put it there, and
# bring main back to how it was before.
setup() { put feature.txt feature; new_commit "Add feature"; }
solve() { fit branch feature && fit reset HEAD~1; }
solve_git() { git branch feature && git reset -q --hard HEAD~1; }
check() { holds feature feature.txt feature && lacks main feature.txt && test "$(commits main)" = 1 && test ! -f "$REPO/feature.txt"; }
