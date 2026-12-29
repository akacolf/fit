# shown
# The work in the workspace `login` is finished. Get it onto the branch main, as one commit
# with the message "Add login".
setup() { fit spawn login; put "$(ws login)/login.txt" login; (cd "$(ws login)" && fit checkpoint); }
solve() { cd "$(ws login)" && fit land -m "Add login"; }
solve_git() {
  cd "$(ws login)" && git reset -q --soft main && git commit -qm "Add login"
  cd "$REPO" && git merge -q --ff-only login
}
check() { holds main login.txt login && test "$(subject main)" = "Add login" && test "$(commits main)" = 2; }
