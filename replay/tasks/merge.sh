# held back
# Merge the branch `redesign` into main. Both changed b.txt: there, what `redesign` says counts.
# All other changes of both have to stay.
setup() {
  git checkout -qb redesign; put b.txt redesign; put look.txt look; new_commit Redesign
  git checkout -q main; put b.txt main; put c.txt c; new_commit "On main"
}
solve() {
  fit spawn m && cd "$(ws m)" && put b.txt redesign
  fit merge redesign --at "$(git rev-parse main)" --resolved b.txt
}
solve_git() {
  ! git merge -q redesign >/dev/null && put b.txt redesign && git add b.txt && git commit -qm "Merge redesign"
}
check() {
  holds main b.txt redesign && holds main look.txt look && holds main c.txt c &&
    git -C "$REPO" merge-base --is-ancestor redesign main
}
