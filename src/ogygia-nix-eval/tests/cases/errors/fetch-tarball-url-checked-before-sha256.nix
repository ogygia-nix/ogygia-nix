# Nix interns url at startup, so it is forced before sha256 and its throw is
# caught before the bad hash, which tryEval could not catch, is reached.
builtins.tryEval (fetchTarball {
  sha256 = "a";
  url = throw "x";
})
