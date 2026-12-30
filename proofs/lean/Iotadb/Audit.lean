/-
The axiom audit.

Every theorem the gate requires is printed with `#print axioms`. The gate reads these lines and
refuses the run when a theorem depends on an axiom outside the standard three
(`propext`, `Classical.choice`, `Quot.sound`), and refuses the run when a placeholder or a
forbidden token appears anywhere in the hand-written Lean.

The theorem list here is the gate's list: if a theorem is not printed, it is not audited, and the
gate fails.
-/
import Iotadb.Journal

#print axioms Iotadb.Journal.scan_wellFormed
#print axioms Iotadb.Journal.scanWhole_is_prefix
#print axioms Iotadb.Journal.scan_is_prefix
#print axioms Iotadb.Journal.scanWhole_wellFormed
#print axioms Iotadb.Journal.scanTorn_ignores_the_tail
#print axioms Iotadb.Journal.scan_never_partial
#print axioms Iotadb.Journal.wellFormedB_facts
#print axioms Iotadb.Journal.apply_append
#print axioms Iotadb.Journal.replay_append
