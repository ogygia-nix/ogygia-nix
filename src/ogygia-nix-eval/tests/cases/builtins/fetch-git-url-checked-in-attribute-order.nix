# Attributes are reached in the order their names were first interned. Nix
# interns name and url at startup, name first, and rev before foo here, so the
# throw in each set is reached before the error tryEval could not catch.
let
  caught = e: !(builtins.tryEval e).success;
in
map caught [
  (fetchGit {
    rev = [ ];
    url = throw "x";
  })
  (fetchGit {
    url = "a";
    name = throw "x";
  })
  (fetchGit {
    foo = [ ];
    rev = throw "x";
    url = "https://example.com/a";
  })
]
