-------------------------- MODULE XetHub --------------------------
EXTENDS Naturals
CONSTANT Mode
W == {1,2}
Pins == {0,1,2}
VARIABLES gen, head, base, seen, phase, durable, history, stale

Init == /\ gen = 0 /\ head = 1
        /\ base = [w \in W |-> 0] /\ seen = [w \in W |-> 0]
        /\ phase = [w \in W |-> "idle"]
        /\ durable = {1} /\ history = {1} /\ stale = FALSE

\* The two writers can each publish either verified content identity.
Stage(w) ==
    /\ phase[w] = "idle" /\ gen < 3
    /\ base' = [base EXCEPT ![w] = gen]
    /\ seen' = [seen EXCEPT ![w] = head]
    /\ phase' = [phase EXCEPT ![w] = "staged"]
    /\ UNCHANGED <<gen,head,durable,history,stale>>

\* Successful reconstruction, both identities and immutable storage.
Verify(w,p) ==
    /\ phase[w] = "staged"
    /\ durable' = durable \cup {p}
    /\ phase' = [phase EXCEPT ![w] = "ready"]
    /\ UNCHANGED <<gen,head,base,seen,history,stale>>

Publish(w,p) ==
    /\ gen < 3
    /\ ((phase[w] = "ready" /\ p \in durable) \/ (Mode = "early" /\ phase[w] = "staged"))
    /\ (IF Mode = "pin" THEN (seen[w] = head /\ p # head) ELSE base[w] = gen)
    /\ stale' = (base[w] # gen)
    /\ gen' = gen + 1 /\ head' = p
    /\ history' = history \cup {p}
    /\ phase' = [phase EXCEPT ![w] = "idle"]
    /\ UNCHANGED <<base,seen,durable>>

\* Cancel, digest failure, rejected writer or loss of volatile session.
Abort(w) ==
    /\ phase[w] # "idle"
    /\ phase' = [phase EXCEPT ![w] = "idle"]
    /\ UNCHANGED <<gen,head,base,seen,durable,history,stale>>

Restart ==
    /\ phase' = [w \in W |-> "idle"]
    /\ durable' = IF Mode = "volatile" THEN {1} ELSE durable
    /\ UNCHANGED <<gen,head,base,seen,history,stale>>

Next == Restart \/ (\E w \in W : Stage(w) \/ (\E p \in {1,2} : Verify(w,p) \/ Publish(w,p)) \/ Abort(w))
NoStale == ~stale
Readable == head \in history /\ history \subseteq durable
TypeOK == gen \in 0..3 /\ head \in Pins /\ durable \subseteq Pins
==================================================================
