# held back
# Give the commit "Release 1.0" the tag v1.0.
setup() { put v.txt 1.0; new_commit "Release 1.0"; put v.txt 1.1-dev; new_commit "Go on"; }
solve() { fit tag v1.0 --at main~1; }
solve_git() { git tag v1.0 main~1; }
check() { test "$(git -C "$REPO" rev-parse -q --verify 'v1.0^{commit}')" = "$(git -C "$REPO" rev-parse main~1)"; }
