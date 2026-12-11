let
  f = x: x;
  g = builtins.add 1;
  a = builtins.add;
  result = builtins.tryEval builtins.add;
in
with builtins;
[
  # Separate lookups and wrappers must not acquire a shared function identity.
  (tryEval add == tryEval add)
  (tryEval head == tryEval head)
  (tryEval (if true then f else f) == tryEval (if true then f else f))
  (tryEval (if true then g else g) == tryEval (if true then g else g))
  (tryEval (if true then fromTOML else fromTOML) == tryEval (if true then fromTOML else fromTOML))
  # Already shared arguments and result sets retain their identity.
  (tryEval f == tryEval f)
  (tryEval g == tryEval g)
  (tryEval a == tryEval a)
  (tryEval fromTOML == tryEval fromTOML)
  (result == result)
  # Non-functions and catchable failures retain their usual results.
  (tryEval 1 == tryEval 1)
  (tryEval (throw "x"))
  (tryEval (assert false; 1))
]
