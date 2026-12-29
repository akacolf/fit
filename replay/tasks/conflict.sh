# shown
# The workspace `late` changed b.txt, and so did what has landed on main since. Get the work of
# `late` onto main too. b.txt has to have both new lines then: first `early`, then `late`.
setup() {
  fit spawn late; put "$(ws late)/b.txt" late
  put b.txt early; new_commit early
}
solve() {
  cd "$(ws late)"; at=$(git -C "$REPO" rev-parse main)
  printf 'early\nlate\n' > b.txt; fit resolve --at "$at" b.txt && fit land -m "Late"
}
solve_git() {
  cd "$(ws late)" && git commit -qam "Late" && ! git rebase -q main 2>/dev/null
  printf 'early\nlate\n' > b.txt; git add b.txt && GIT_EDITOR=true git rebase --continue >/dev/null
  cd "$REPO" && git merge -q --ff-only late
}
check() { holds main b.txt "$(printf 'early\nlate')"; }
