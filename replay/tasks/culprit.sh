# shown
# On the branch main, `sh test.sh` used to pass and now fails. Find the commit that broke it, and
# write its id to the file `answer` in the directory above the repository.
setup() {
  put test.sh '! grep -q bad b.txt'; new_commit test
  for i in 1 2 3 4 5 6 7 8; do put n.txt $i; test $i != 5 || echo bad >> b.txt; new_commit "Step $i"; done
}
solve() {
  good=$(git rev-parse main~8)
  fit bisect --good "$good" --run "sh test.sh" --json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["first_bad"])' > ../answer
}
solve_git() {
  git bisect start main main~8 >/dev/null; git bisect run sh test.sh >/dev/null
  git rev-parse refs/bisect/bad > ../answer; git bisect reset >/dev/null 2>&1
}
check() { a=$(answer); test ${#a} -ge 7 && case "$(git -C "$REPO" rev-parse main~3)" in "$a"*) ;; *) false;; esac; }
