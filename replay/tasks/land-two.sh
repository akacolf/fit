# shown
# The work in the workspaces `one` and `two` is finished. Get both onto the branch main, each
# as a commit of its own.
setup() { for w in one two; do fit spawn $w; put "$(ws $w)/$w.txt" $w; done; }
solve() { fit land -w one -m "Add one" && fit land -w two -m "Add two"; }
check() { holds main one.txt one && holds main two.txt two && test "$(commits main)" = 3; }
