----------------------- MODULE Delivery -----------------------
EXTENDS Naturals
CONSTANTS Bound, CheckParent, CheckScope
VARIABLES rev, sparse, pending, granted
vars == <<rev,sparse,pending,granted>>
Keys == 1..3
Initial == [k \in Keys |-> 0]
Target(i) == (i % 3) + 1
Value(i) == IF i % 4 = 0 THEN 0 ELSE i
RECURSIVE Oracle(_)
Oracle(i) == IF i = 0 THEN Initial
             ELSE [k \in Keys |-> IF k = Target(i) THEN Value(i) ELSE Oracle(i-1)[k]]
Init == /\ rev = 0 /\ sparse = Initial /\ pending = 0 /\ granted = TRUE
Fetch == /\ pending = 0
         /\ pending' \in 1..Bound
         /\ UNCHANGED <<rev,sparse,granted>>
Revoke == /\ granted /\ granted' = FALSE /\ UNCHANGED <<rev,sparse,pending>>
Drop == /\ pending # 0 /\ pending' = 0 /\ UNCHANGED <<rev,sparse,granted>>
Commit == /\ pending # 0
          /\ (~CheckParent \/ pending = rev+1)
          /\ (~CheckScope \/ granted)
          /\ rev' = pending
          /\ sparse' = [sparse EXCEPT ![Target(pending)] = Value(pending)]
          /\ pending' = 0
          /\ UNCHANGED granted
Next == Fetch \/ Revoke \/ Drop \/ Commit
Exact == sparse = Oracle(rev)
NoRevokedCommit == [][~granted => rev' = rev]_vars
===============================================================
