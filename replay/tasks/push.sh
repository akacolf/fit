# shown
# Send the branch main to the remote `origin`. Others may have pushed there meanwhile: none of
# their work and none of yours may be lost.
setup() {
  git init -q --bare -b main ../origin.git; git remote add origin "$REPO/../origin.git"
  git push -q -u origin main; git clone -q ../origin.git ../other
  put ../other/theirs.txt theirs; git -C ../other add -A; git -C ../other commit -qm Theirs
  git -C ../other push -q origin main; put ours.txt ours; new_commit Ours
}
solve() { fit pull && fit push; }
solve_git() { git pull -q --rebase && git push -q; }
check() {
  for f in ours theirs; do
    test "$(git -C "$REPO/../origin.git" show main:$f.txt 2>/dev/null)" = $f || return 1
  done
}
