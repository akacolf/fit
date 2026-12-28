# shown
# In the workspace `app`, something went wrong after the checkpoint "works". Bring its files
# back to how they were then. Do not land anything.
setup() {
  fit spawn app; cd "$(ws app)"
  put app.txt one; fit checkpoint -m "works"
  put app.txt two; put b.txt broken; fit checkpoint -m "more"
  rm a.txt; put app.txt three
}
solve() {
  cd "$(ws app)"
  id=$(fit log --json | python3 -c 'import json, sys
print(next(c["id"] for c in json.load(sys.stdin)["checkpoints"] if c.get("message") == "works"))')
  fit undo --to "$id"
}
solve_git() {
  cd "$(ws app)" && git reset -q --hard "$(git log --format=%h --grep='^works$')" && git clean -fdq
}
check() { cd "$(ws app)" && test "$(cat app.txt)" = one && test "$(cat b.txt)" = b && test -f a.txt && test "$(commits main)" = 1; }
