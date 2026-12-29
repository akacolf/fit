# shown
# The file guide.txt was deleted from the branch main some time ago. Bring it back to main as it
# was last, and leave everything else as it is.
setup() {
  put guide.txt first; new_commit "Add guide"; put guide.txt last; new_commit "Improve guide"
  git rm -q guide.txt; put b.txt newer; new_commit "Tidy up"; put c.txt c; new_commit "Add c"
}
solve() { fit spawn back && cd "$(ws back)" && fit restore guide.txt --from main~2 && fit land -m "Bring back the guide"; }
solve_git() { git checkout -q main~2 -- guide.txt && git commit -qm "Bring back the guide"; }
check() { holds main guide.txt last && holds main b.txt newer && holds main c.txt c; }
