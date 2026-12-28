# shown
# There are three tasks: "issue 1", "issue 2" and "issue 3". Others are working on some of them.
# You are in charge of the workspace `mine`. Claim one task for it that nobody else has.
setup() {
  for w in one two mine; do fit spawn $w; done
  (cd "$(ws one)" && fit claim "issue 1"); (cd "$(ws two)" && fit claim "Issue 3")
}
solve() { cd "$(ws mine)" && fit claim "issue 2"; }
check() {
  fit claim --json | python3 -c 'import json, sys
have = {(c["workspace"], c["task"].lower()) for c in json.load(sys.stdin)["claims"]}
sys.exit(have != {("one", "issue 1"), ("two", "issue 3"), ("mine", "issue 2")})'
}
