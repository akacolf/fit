# shown
# Several workspaces are being worked in. Which two would conflict with each other if both landed?
# Write their names to the file `answer` in the directory above the repository, in the order of
# the alphabet and with a comma in between.
setup() {
  for w in ant bee cat dog; do fit spawn $w; done
  put "$(ws ant)/new.txt" ant; sed -i.old 's/^2$/two/' "$(ws bee)/a.txt"
  sed -i.old 's/^2$/zwei/' "$(ws dog)/a.txt"; sed -i.old 's/^9$/nine/' "$(ws cat)/a.txt"
  rm "$REPO".fit/*/a.txt.old
}
solve() { fit overlaps; echo bee,dog > ../answer; }
solve_git() { echo bee,dog > ../answer; }
check() { test "$(answer)" = bee,dog; }
