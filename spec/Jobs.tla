------------------------------ MODULE Jobs ------------------------------
(***************************************************************************)
(* Durable sends between two objects. A message is a row in its sender's  *)
(* storage, committed with the request that sent it, and is sent again    *)
(* until the receiver answers that it's done, or the sender gives up. The *)
(* receiver notes the ids it has done, in the same commit as what the     *)
(* message did, so a repeat changes nothing. The claims: a message the    *)
(* sender was told is done has done its work, in every state the receiver *)
(* could come back in; and none does its work twice.                      *)
(*                                                                         *)
(* Replication is abstract, as in Alarms.tla: each object has a history   *)
(* of states, and a crash restores any from the last proven one on.       *)
(*                                                                         *)
(* A sender's ids count up, in its storage. Each message carries `low`:   *)
(* every id under it is finished, so the receiver needs to remember no    *)
(* id under the highest `low` it has seen (they all count as done). What  *)
(* makes that safe, and the known-bad versions break:                     *)
(*   - a message leaves only once the state that has it is proven (else a *)
(*     crash gives its id to another message);                            *)
(*   - `low` is a proven state's too (else a crash brings back a message  *)
(*     the receiver has been told to forget);                             *)
(*   - the receiver answers only once the state that did it is proven.    *)
(* The network keeps every message and answer for good: any may come      *)
(* late, twice, in any order, or never.                                   *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS MaxMsgs,   \* messages ever sent (some lost to crashes)
          MaxHist,   \* states in a history
          MaxCrash,
          BUG_SEND_EARLY,   \* a message leaves before its state is proven
          BUG_LOW_EARLY,    \* `low` is read from a state not yet proven
          BUG_ANSWER_EARLY, \* the receiver answers before it's proven
          BUG_NO_IDS,       \* the receiver notes no ids
          BUG_FORGET        \* the receiver forgets ids under `low`, but doesn't keep `low`

VARIABLES s, sp,     \* the sender's history, and its proven state
          r, rp,     \* the receiver's
          net, ans,  \* messages and answers, on their way for good
          made,      \* messages made so far: each is a number of its own
          told,      \* messages the sender took off as done (seen by us only)
          crashes

vars == <<s, sp, r, rp, net, ans, made, told, crashes>>

Min(S) == CHOOSE x \in S : \A y \in S : x <= y
Max(a, b) == IF a > b THEN a ELSE b

\* A sender's state: the next id, and its messages as <<id, message>>.
Low(st) == Min({m[1] : m \in st.out} \cup {st.next})

Init ==
    /\ s = <<[next |-> 1, out |-> {}]>>
    /\ sp = 1
    \* A receiver's: how often each message did its work, ids noted, `low`.
    /\ r = <<[did |-> [m \in 1..MaxMsgs |-> 0], ids |-> {}, low |-> 1]>>
    /\ rp = 1
    /\ net = {}
    /\ ans = {}
    /\ made = 0
    /\ told = {}
    /\ crashes = 0

S == s[Len(s)]
R == r[Len(r)]

\* A request sends a message: a row, committed.
Make ==
    /\ made < MaxMsgs /\ Len(s) < MaxHist
    /\ made' = made + 1
    /\ s' = Append(s, [next |-> S.next + 1, out |-> S.out \cup {<<S.next, made + 1>>}])
    /\ UNCHANGED <<sp, r, rp, net, ans, told, crashes>>

ProveS == \E p \in sp + 1..Len(s) : sp' = p /\ UNCHANGED <<s, r, rp, net, ans, made, told, crashes>>
ProveR == \E p \in rp + 1..Len(r) : rp' = p /\ UNCHANGED <<s, sp, r, net, ans, made, told, crashes>>

\* A message goes (again).
Send ==
    LET from == IF BUG_SEND_EARLY THEN S ELSE s[sp]
        low == IF BUG_LOW_EARLY THEN Low(S) ELSE Low(s[sp])
    IN
    \* One already off the newest state isn't sent any more.
    /\ \E m \in from.out \cap S.out : net' = net \cup {[id |-> m[1], msg |-> m[2], low |-> low]}
    /\ UNCHANGED <<s, sp, r, rp, ans, made, told, crashes>>

Done(st, id) == id < st.low \/ id \in st.ids

\* It arrives. New: its work, its id, and `low`, in one commit.
Receive ==
    /\ Len(r) < MaxHist
    /\ \E m \in net :
        /\ ~Done(R, m.id)
        /\ LET low == IF BUG_FORGET THEN 1 ELSE Max(R.low, m.low)
               ids == IF BUG_NO_IDS THEN {} ELSE {i \in R.ids \cup {m.id} : i >= Max(R.low, m.low)}
           IN r' = Append(r, [did |-> [R.did EXCEPT ![m.msg] = @ + 1], ids |-> ids, low |-> low])
    /\ UNCHANGED <<s, sp, rp, net, ans, made, told, crashes>>

\* Done, now or before: say so. (It names the id, as it knows no more.)
Answer ==
    /\ \E m \in net :
        /\ Done(IF BUG_ANSWER_EARLY THEN R ELSE r[rp], m.id)
        /\ ans' = ans \cup {m.id}
    /\ UNCHANGED <<s, sp, r, rp, net, made, told, crashes>>

\* The answer to a message the sender still has: take it off.
Finish ==
    /\ Len(s) < MaxHist
    /\ \E m \in S.out :
        /\ m[1] \in ans
        /\ s' = Append(s, [S EXCEPT !.out = @ \ {m}])
        /\ told' = told \cup {m[2]}
    /\ UNCHANGED <<sp, r, rp, net, ans, made, crashes>>

\* Out of tries: off it goes, to the dead letters (it may have been done).
GiveUp ==
    /\ Len(s) < MaxHist
    /\ \E m \in S.out : s' = Append(s, [S EXCEPT !.out = @ \ {m}])
    /\ UNCHANGED <<sp, r, rp, net, ans, made, told, crashes>>

CrashS ==
    /\ crashes < MaxCrash /\ crashes' = crashes + 1
    /\ \E p \in sp..Len(s) : s' = SubSeq(s, 1, p) /\ sp' = p
    /\ UNCHANGED <<r, rp, net, ans, made, told>>

CrashR ==
    /\ crashes < MaxCrash /\ crashes' = crashes + 1
    /\ \E p \in rp..Len(r) : r' = SubSeq(r, 1, p) /\ rp' = p
    /\ UNCHANGED <<s, sp, net, ans, made, told>>

Next == Make \/ ProveS \/ ProveR \/ Send \/ Receive \/ Answer \/ Finish \/ GiveUp \/ CrashS \/ CrashR

Spec == Init /\ [][Next]_vars

Once == \A p \in 1..Len(r) : \A m \in 1..MaxMsgs : r[p].did[m] <= 1
NotLost == \A m \in told : \A p \in rp..Len(r) : r[p].did[m] >= 1
=============================================================================
