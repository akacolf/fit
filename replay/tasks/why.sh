# held back
# Which commit brought the line `seven` into a.txt? Write its id to the file `answer` in the
# directory above the repository.
setup() {
  put c.txt c; new_commit "Add c"
  sed -i.old 's/^7$/seven/' a.txt; rm a.txt.old; new_commit "Spell it"
  sed -i.old 's/^2$/two/' a.txt; rm a.txt.old; new_commit "Spell more"
}
solve() { fit why a.txt:7; git rev-parse main~1 > ../answer; }
solve_git() { git blame -s -L7,7 a.txt | cut -d' ' -f1 | tr -d '^' > ../answer; }
check() { a=$(answer); test ${#a} -ge 7 && case "$(git -C "$REPO" rev-parse main~1)" in "$a"*) ;; *) false;; esac; }
