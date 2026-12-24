------------------------------ MODULE Many ------------------------------
(***************************************************************************)
(* An object that takes other requests while one waits (`max_concurrent`). *)
(* A request runs in stretches. Each is a transaction of its own, which   *)
(* commits before what it asked for goes out. Here a request has two: it  *)
(* does something, calls another process, and once that's answered does   *)
(* the rest and answers.                                                   *)
(*                                                                         *)
(* Replication is abstract, as in Jobs.tla: the object has a history of   *)
(* commits, and a crash or a takeover restores any from the last proven   *)
(* one on. The cell's memory goes with it, and every request part-way. A  *)
(* trap takes the memory too, but no commit. A request whose caller gave  *)
(* up may be stopped where it waits (`stop_on_timeout`): it alone goes,   *)
(* and what it committed stays.                                            *)
(*                                                                         *)
(* The work: a message that may come any number of times (a durable       *)
(* send), an alarm that's due, and a request that only reads. The claims: *)
(*   - nothing leaves, at a wait or at the end, that rests on a state the *)
(*     object could still lose (`Gate`);                                   *)
(*   - a message answered as done has all its work done, for good         *)
(*     (`NotLost`), and its last stretch never happens twice (`Once`);    *)
(*   - an alarm is still there to fire until its handler is done          *)
(*     (`AlarmKept`).                                                      *)
(* What makes them hold, and the known-bad versions break:                *)
(*   - a call at a wait goes through the gate, as an answer does, even    *)
(*     from a stretch that wrote nothing: it may have read another's;     *)
(*   - what a stretch let out counts only for the activation it ran in;   *)
(*   - a message is noted, and an alarm cleared, by the stretch that      *)
(*     answers, not the first;                                             *)
(*   - a repeat of a message still part-way is turned away;               *)
(*   - nothing more runs for a request that was stopped, though what it   *)
(*     waits for still comes; and a stop settles nothing: the message     *)
(*     isn't done, and the alarm is still due.                             *)
(* Not claimed: that the first stretch happens once. A request that's cut *)
(* off part-way and comes again starts from the top.                      *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS MaxReqs,   \* requests ever started
          MaxHist,   \* commits in the history
          MaxCrash,
          BUG_CALL_EARLY,   \* a call leaves at its wait, unproven
          BUG_READ_EARLY,   \* ...only from a stretch that wrote nothing
          BUG_ANY_ACT,      \* a stretch counts for whichever activation is current
          BUG_NOTE_EARLY,   \* the first stretch notes the message
          BUG_REPEAT_RUNS,  \* a repeat runs while the first is part-way
          BUG_ALARM_EARLY,  \* the first stretch clears the alarm
          BUG_STOP_GOES_ON, \* a stopped request goes on once its call is back
          BUG_STOP_SETTLES  \* a stop notes the message, and clears the alarm

VARIABLES h, p,     \* the commits, and how many are proven
          act,      \* the activation: one more each time it's restored
          reqs,     \* part-way: <<number, work>>
          held,     \* what stretches let out, waiting for the gate
          left,     \* what has left, for good
          made, crashes,
          stopped   \* requests that were (only the bug looks)

vars == <<h, p, act, reqs, held, left, made, crashes, stopped>>

Works == {"message", "alarm", "read"}

\* A commit: whose, which stretch, and what it settled.
Note(w, k) == w = "message" /\ (k = 2 \/ BUG_NOTE_EARLY)
Clear(w, k) == w = "alarm" /\ (k = 2 \/ BUG_ALARM_EARLY)

Has(st, w, k) == \E i \in 1..Len(st) : st[i].work = w /\ st[i].k = k
Noted(st) == \E i \in 1..Len(st) : st[i].note
Cleared(st) == \E i \in 1..Len(st) : st[i].clear

Init ==
    /\ h = <<>> /\ p = 0
    /\ act = 1
    /\ reqs = {}
    /\ held = {} /\ left = {}
    /\ made = 0 /\ crashes = 0 /\ stopped = {}

\* A stretch of request n: commit if it wrote, and let `kind` out.
Stretch(n, w, k, writes, kind) ==
    LET new == IF writes THEN Append(h, [n |-> n, work |-> w, k |-> k, note |-> Note(w, k), clear |-> Clear(w, k)]) ELSE h
    IN /\ Len(new) <= MaxHist
       /\ h' = new
       /\ held' = held \cup {[n |-> n, work |-> w, kind |-> kind, wrote |-> writes, act |-> act, seen |-> new]}

AtWork(w) == \E r \in reqs : r[2] = w

Start(w) ==
    /\ made < MaxReqs
    /\ w = "message" => ~Noted(h) /\ (~AtWork(w) \/ BUG_REPEAT_RUNS)
    /\ w = "alarm" => ~Cleared(h) /\ ~AtWork(w)
    /\ made' = made + 1
    /\ reqs' = reqs \cup {<<made + 1, w>>}
    \* A message's first stretch may write or not; an alarm's says it's at work.
    /\ \E writes \in (IF w = "message" THEN BOOLEAN ELSE {w = "alarm"}) : Stretch(made + 1, w, 1, writes, "call")
    /\ UNCHANGED <<p, act, left, crashes, stopped>>

\* A repeat of one that's done: the host says so, and nothing runs.
Repeat ==
    /\ made < MaxReqs /\ Noted(h)
    /\ made' = made + 1
    /\ Stretch(made + 1, "message", 0, FALSE, "answer")
    /\ UNCHANGED <<p, act, reqs, left, crashes, stopped>>

\* Its call is answered, so it went out: the rest of the request.
Finish ==
    /\ \E r \in reqs \cup (IF BUG_STOP_GOES_ON THEN stopped ELSE {}) :
        /\ \E o \in left : o.n = r[1] /\ o.kind = "call"
        /\ reqs' = reqs \ {r} /\ stopped' = stopped \ {r}
        /\ Stretch(r[1], r[2], 2, r[2] # "read", "answer")
    /\ UNCHANGED <<p, act, left, made, crashes>>

\* Its caller gave up on it, and it goes. (In the middle of a stretch: once
\* that's over, so it's as if it came then.) An alarm has no caller: but its
\* time runs out too, and the host ends it the same way.
Stop ==
    /\ \E r \in reqs :
        /\ reqs' = reqs \ {r} /\ stopped' = stopped \cup {r}
        /\ IF BUG_STOP_SETTLES /\ Len(h) < MaxHist
           THEN h' = Append(h, [n |-> r[1], work |-> r[2], k |-> 0, note |-> r[2] = "message", clear |-> r[2] = "alarm"])
           ELSE h' = h
    /\ UNCHANGED <<p, act, held, left, made, crashes>>

Prove == \E q \in p + 1..Len(h) : p' = q /\ UNCHANGED <<h, act, reqs, held, left, made, crashes, stopped>>

\* The gate.
Leave ==
    /\ \E o \in held :
        /\ o.act = act \/ BUG_ANY_ACT
        /\ \/ Len(o.seen) <= p
           \/ BUG_CALL_EARLY /\ o.kind = "call"
           \/ BUG_READ_EARLY /\ ~o.wrote
        /\ held' = held \ {o}
        /\ left' = left \cup {o}
    /\ UNCHANGED <<h, p, act, reqs, made, crashes, stopped>>

\* A crash or a takeover. What was let out may still be on its way to the gate.
Crash ==
    /\ crashes < MaxCrash /\ crashes' = crashes + 1
    /\ \E q \in p..Len(h) : h' = SubSeq(h, 1, q) /\ p' = q
    /\ act' = act + 1
    /\ reqs' = {} /\ stopped' = {}
    /\ UNCHANGED <<held, left, made>>

\* A stretch traps: it commits nothing, and takes the memory with it.
Trap ==
    /\ reqs # {} /\ reqs' = {} /\ stopped' = {}
    /\ UNCHANGED <<h, p, act, held, left, made, crashes>>

Next == (\E w \in Works : Start(w)) \/ Repeat \/ Finish \/ Stop \/ Prove \/ Leave \/ Crash \/ Trap

Spec == Init /\ [][Next]_vars

Prefix(a, b) == Len(a) <= Len(b) /\ SubSeq(b, 1, Len(a)) = a

Gate == \A o \in left : Prefix(o.seen, SubSeq(h, 1, p))
NotLost == (\E o \in left : o.kind = "answer" /\ o.work = "message") => Has(SubSeq(h, 1, p), "message", 2)
Once == Cardinality({i \in 1..Len(h) : h[i].work = "message" /\ h[i].k = 2}) <= 1
AlarmKept == \A q \in p..Len(h) : Cleared(SubSeq(h, 1, q)) => Has(SubSeq(h, 1, q), "alarm", 2)
=============================================================================
