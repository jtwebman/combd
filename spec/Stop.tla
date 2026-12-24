------------------------------ MODULE Stop ------------------------------
(***************************************************************************)
(* A `call` to an object in a fleet, whose caller gives up on it and asked *)
(* for it to stop then (`stop_on_timeout`): `Loop::stop` in http.rs.       *)
(*                                                                         *)
(* The request starts at the caller's node. A node that has it asks who    *)
(* owns the object, which takes a while; then it runs it, or passes it on. *)
(* Objects move, so it may be passed on again (at most MaxHops times), or  *)
(* find out only once it's here that it has to go elsewhere. A stop goes   *)
(* the same way after it, on the same links, which are in order: each node *)
(* marks it if it's still waiting there, ends it if it runs, and tells the *)
(* node it was passed on to. Links and nodes may fail; a request on them   *)
(* then is lost, or runs on with nobody to stop it, as a crash cuts the    *)
(* link that a stop would take: so the claims are for runs where nothing   *)
(* failed (`lost`).                                                        *)
(*                                                                         *)
(* The claims:                                                             *)
(*   - it runs at most at one node at a time (`OneRun`);                    *)
(*   - once a stop has got as far as it goes, the request isn't running,   *)
(*     and never will (`Ends`);                                            *)
(*   - it never begins at a node that was told (`ToldNever`);              *)
(*   - its caller gets one answer: its own, or the timeout (`OneAnswer`);  *)
(*   - with no stop asked for, a timeout ends nothing (`GoesOn`).          *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS Nodes, MaxHops,
          Asks,             \* the call says `stop_on_timeout`
          MaxLost,          \* links that fail
          BUG_NO_MARK,      \* one waiting for its owner isn't marked
          BUG_MARK_STAYS,   \* a marked one is passed on all the same
          BUG_NO_CHASE,     \* a node doesn't tell the one it passed it on to
          BUG_OVERTAKES     \* a stop may arrive before its request

Caller == CHOOSE n \in Nodes : TRUE

VARIABLES at,      \* at[n]: "no", "waits", "runs", "passed", "done"
          to,      \* where n passed it on
          marked,  \* told to stop while it waited
          told,    \* a stop came here
          link,    \* link[a, b]: what's on its way, in order
          hops, answers, timedout, lost, ended
vars == <<at, to, marked, told, link, hops, answers, timedout, lost, ended>>

Links == {l \in Nodes \X Nodes : l[1] # l[2]}

Init ==
    /\ at = [n \in Nodes |-> IF n = Caller THEN "waits" ELSE "no"]
    /\ to = [n \in Nodes |-> n]
    /\ marked = {} /\ told = {}
    /\ link = [l \in Links |-> <<>>]
    /\ hops = 0 /\ answers = 0 /\ lost = 0
    /\ timedout = FALSE /\ ended = FALSE

\* It's this node's: it runs, unless it was marked: then that's its end.
Run(n) ==
    /\ at[n] = "waits"
    /\ at' = [at EXCEPT ![n] = IF n \in marked THEN "done" ELSE "runs"]
    /\ UNCHANGED <<to, marked, told, link, hops, answers, timedout, lost, ended>>

\* It's another's.
Pass(n, m) ==
    /\ at[n] = "waits" /\ m # n /\ at[m] \in {"no"} /\ hops < MaxHops
    /\ n \notin marked \/ BUG_MARK_STAYS
    /\ at' = [at EXCEPT ![n] = "passed"]
    /\ to' = [to EXCEPT ![n] = m]
    /\ hops' = hops + 1
    /\ link' = [link EXCEPT ![<<n, m>>] = Append(@, "req")]
    /\ UNCHANGED <<marked, told, answers, timedout, lost, ended>>

\* A marked one goes nowhere else.
Drop(n) ==
    /\ at[n] = "waits" /\ n \in marked
    /\ at' = [at EXCEPT ![n] = "done"]
    /\ UNCHANGED <<to, marked, told, link, hops, answers, timedout, lost, ended>>

\* It ends by itself. Its answer counts if its caller still waits.
Done(n) ==
    /\ at[n] = "runs"
    /\ at' = [at EXCEPT ![n] = "done"]
    /\ ended' = TRUE
    /\ answers' = IF timedout THEN answers ELSE answers + 1
    /\ UNCHANGED <<to, marked, told, link, hops, timedout, lost>>

\* What a node does with a stop.
Told(n, l) ==
    /\ told' = told \cup {n}
    /\ marked' = IF at[n] = "waits" /\ ~BUG_NO_MARK THEN marked \cup {n} ELSE marked
    /\ at' = IF at[n] = "runs" THEN [at EXCEPT ![n] = "done"] ELSE at
    /\ link' = IF at[n] = "passed" /\ ~BUG_NO_CHASE THEN [l EXCEPT ![<<n, to[n]>>] = Append(@, "stop")] ELSE l

Timeout ==
    /\ ~timedout /\ answers = 0
    /\ timedout' = TRUE /\ answers' = answers + 1
    /\ IF Asks THEN Told(Caller, link) ELSE UNCHANGED <<told, marked, at, link>>
    /\ UNCHANGED <<to, hops, lost, ended>>

Arrive(a, b, i) ==
    /\ i \in 1..Len(link[<<a, b>>]) /\ (i = 1 \/ BUG_OVERTAKES)
    /\ LET q == link[<<a, b>>]
           l == [link EXCEPT ![<<a, b>>] = SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))]
       IN IF q[i] = "req"
          THEN at' = [at EXCEPT ![b] = "waits"] /\ link' = l /\ UNCHANGED <<told, marked>>
          ELSE Told(b, l)
    /\ UNCHANGED <<to, hops, answers, timedout, lost, ended>>

\* A link fails, with all that's on it.
Lose(a, b) ==
    /\ lost < MaxLost /\ link[<<a, b>>] # <<>>
    /\ lost' = lost + 1
    /\ link' = [link EXCEPT ![<<a, b>>] = <<>>]
    /\ UNCHANGED <<at, to, marked, told, hops, answers, timedout, ended>>

Next ==
    \/ Timeout
    \/ \E n \in Nodes : Run(n) \/ Drop(n) \/ Done(n) \/ \E m \in Nodes : Pass(n, m)
    \/ \E l \in Links : Lose(l[1], l[2]) \/ \E i \in 1..2 : Arrive(l[1], l[2], i)

Spec == Init /\ [][Next]_vars

Quiet == \A l \in Links : link[l] = <<>>
OneRun == Cardinality({n \in Nodes : at[n] \in {"waits", "runs"}}) + Cardinality({l \in Links : \E i \in 1..Len(link[l]) : link[l][i] = "req"}) <= 1
Ends == (timedout /\ Asks /\ Quiet /\ lost = 0) => \A n \in Nodes : at[n] # "runs" /\ (at[n] = "waits" => n \in marked)
ToldNever == \A n \in told : at[n] # "runs"
OneAnswer == answers <= 1 /\ (timedout => answers = 1)
GoesOn == ~Asks => told = {} /\ marked = {} /\ (lost = 0 /\ (\A n \in Nodes : at[n] \in {"no", "passed", "done"}) /\ Quiet => ended)
=============================================================================
