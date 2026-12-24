# Specs

`Catalog.tla` is the catalog: deploys, vars, secrets, the state of every
app. The bucket keeps it as an append-only log, and every node keeps a copy
(SQLite, in memory or on disk). A write reads the log's head, checks its
change against the state there (here: no two apps hold one domain), writes
the next slot only if it's empty (a conditional write), and is acknowledged
only after that. Two writers can never both take a slot, so there's one
order and no leader is needed for safety. Writers push each change to
every node; pushes may be lost, repeated, or come in any order, and a node
applies entry n+1 only after n, fetching gaps from the bucket. A node may
crash and keep its copy (disk) or lose it (memory).

The log is trimmed: a node writes a snapshot (the state at slot k, from its
copy), and only then are slots up to k deleted. A deleted slot is empty
again, so a slow writer whose check used an old head could write it, and
"only if empty" would let it. So after a write, the writer reads the
snapshot: if it covers the slot, the write didn't count, and it checks
again. But the stray bytes stay in the slot, and a node catching up could
read them: so a reader, too, reads the snapshot again after reading slots,
and if it covers them, starts from the snapshot instead. The first version
of this spec let only writers meet a trimmed slot (readers read the true
log, not the bucket's bytes); the simulator found the reader's half, and
the spec has it now.

Four invariants: no acknowledged change is lost, every node's copy is the
start of the log, no two apps ever hold one domain (in the log or any
copy), and every node can still catch up. 58.2 million states, no errors
(13 minutes). Seven known-bad versions must fail:

| Bug | Caught by |
|---|---|
| acknowledge before the write | NoLostAckedChange |
| write a slot without "only if empty" | NoLostAckedChange |
| apply pushes in any order | CopyIsPrefix |
| check against this node's copy, but write at the head | OneAppPerDomain |
| acknowledge a write without checking the snapshot | NoLostAckedChange |
| trim slots the snapshot doesn't cover yet | CanCatchUp |
| catch up without reading the snapshot again | CopyIsPrefix |

The last is the first deploy design: each app's own pointer, checked
against the deploying node's view. Two deploys on two nodes could both
claim a domain. TLC shows it; the log fixes it.

Leases, heartbeats, and leaders aren't in it: they're for liveness. The
ownership spec below already lets any process claim at any time, because
its safety never rested on leases, so moving node heartbeats from the
bucket to the wire changes no proof.

`Ownership.tla` is the D2 protocol for who owns a Durable Object, with the
bucket as the only coordinator: a compare-and-swap ownership record, a new
epoch for every activation, a manifest that says which data the new owner
took over, and an output gate that re-reads the record before any write is
acknowledged.

TLC checks three invariants: one writer per epoch, no lost acknowledged write,
and no history rewrite (what an owner proved is where every later owner
starts). The model has crashes, lost replies, uploads that land late, and two
processes with the same node name (a frozen process and its restart). Clocks
aren't modeled: safety must hold with any clock.

Four known-bad versions must fail, each on a different invariant:

| Bug | Caught by |
|---|---|
| acknowledge without re-reading the record | NoLostAckedWrite |
| read the old history before winning the CAS | NoLostAckedWrite |
| no manifest: rebuild from every segment | NoHistoryRewrite |
| a same-node wake keeps its epoch | OneWriterPerEpoch |

`Replication.tla` is D3, fast writes: peers confirm each write, and the
bucket gets batches later. A write is acknowledged once every peer has it. A
new owner fences one peer, which hands back its tail of every epoch. Then the
owner lists the bucket and picks the last epoch with a manifest. Peers drop
entries only after the bucket has them. If a peer is slow or down, a write
the bucket already has can be acknowledged the D2 way, by re-reading the
record. A clean handoff seals the epoch: upload everything, then step down.
A peer drops older epochs' logs once a newer epoch writes to it, so an owner
that finds a newer manifest when it lists the bucket is stale and stops.

Same three invariants. The model has two owners on different nodes, two
peers, crashes, and a superseded owner that keeps sending and uploading until
it notices. 39.9 million states, no errors. TLC found one real bug in the
first design: a new owner skipped the fence because the old epoch had no
manifest yet, and the old owner then wrote one late and served writes that
were lost. The fix: fence unless the old epoch was sealed. The simulator found
another (the stale owner that has to stop), and it's here now too.

Eight known-bad versions must fail:

| Bug | Caught by |
|---|---|
| acknowledge when one peer has it | NoLostAckedWrite |
| never fence | NoLostAckedWrite |
| read the bucket before fencing | NoLostAckedWrite |
| peers drop entries before upload | NoLostAckedWrite |
| seal before everything is uploaded | NoLostAckedWrite |
| fence only if the old epoch wrote a manifest | NoLostAckedWrite |
| acknowledge what's uploaded without re-reading the record | NoLostAckedWrite |
| a stale owner writes its manifest after a newer one | NoLostAckedWrite |

**A peer that loses its disk** (`RepWipe.cfg`, at most one wipe: two lost
disks at once really can lose writes). It comes back empty, having forgotten
what it held and whom it fenced. So before it answers anything, it reads the
ownership record (epoch R): it refuses every epoch below R, the fence it lost,
and it speaks only for epochs after R. A fence's answer says which, and a new
owner uses a tail only from a peer that can speak for the epoch it needs.
TLC found a bug in the first try: "the peer has a log of that epoch since
the wipe" isn't enough, because the owner may still be re-sending it, so the
copy can be partial. 143.9 million states (with symmetry), no errors. Two
more known-bad versions must fail:

| Bug | Caught by |
|---|---|
| trust a wiped peer's tail for an epoch it may have lost | NoLostAckedWrite |
| a wiped peer doesn't relearn its fence | NoLostAckedWrite |

**Read leases.** A peer that takes an entry (or an empty round) promises
its epoch: a fence for a newer epoch must wait the promise out. Once every
peer has promised its epoch, the owner holds a lease and answers reads with
no round. Time enters only as one assumption, `Expire`: a promise lapses
only after the owner's lease has ended (the owner trusts less than was
promised, counted from before it was made). New invariant, `NoStaleRead`: a
read under a lease sees every acknowledged write. 95.9 million states, no
errors; with a wiped peer too (`RepWipe.cfg` now has leases), 624 million
states, no errors. Two more known-bad versions must fail:

| Bug | Caught by |
|---|---|
| a fence ignores a peer's promise | NoStaleRead |
| a promise lapses while the owner still trusts it | NoStaleRead |

A peer that has told a newer owner's fence to wait renews the older epoch's
promise no more (in the code, it answers `Kept`), so an old owner that keeps
going can't hold a takeover off forever. That needs no change here: `Renew`
may always not happen, so fewer renewals are behaviors this spec already
checks, and `GetLease` already asks for every peer's promise. (The model
checks safety only; the simulator checks that a takeover then happens.)

The peers are interchangeable, and so are the writes, so TLC checks one of
each set of mirror-image states (`SYMMETRY`); that's sound for invariants,
which is all we check.

**Peer sets, and a node replaced** (2026-10-28). A drill on real nodes
found an object that no node would serve: one node replaced with an empty
disk, then its owner lost. The owner had picked itself as one of its own
two peers, so the object had two copies where the fleet counted three, and
the model couldn't show it: it kept owners and peers apart, with one peer
set for every epoch. Now each epoch has its own set (`pset`), two of a pool
of three peer machines, never its owner's. A claim after no epoch or a
sealed one picks any set. A claim after an unsealed one keeps that epoch's,
so its fence covers it. A peer that lost its disk relearns lazily, on first
touch (`Learn`), as the code does, and speaks for every epoch whose
manifest was written after it came back. The code reads that from the
bucket's times, and may know less, so `Learn` may pick any `born` up to the
record's epoch. Loading from a sealed epoch needs only the fence: the
bucket has all of it, and the peers fenced may be another set that holds
none of it. One more known-bad version must fail:

| Bug | Caught by |
|---|---|
| load with no peer's tail, sealed or not | NoLostAckedWrite |

The model checks safety. Liveness is the simulator's
(`a_lost_disk_and_a_lost_node_strand_nothing`: a replaced node, then a node
lost for good, in 3,000 runs), and the drill's
(`combd/bench/drill/replace-node.sh`).

With peer sets, the model with no wipes checks clean in 213,050,094
distinct states (an hour on 14 cores). With two writes, the wipe model is
too big to finish on a laptop: TLC stopped clean at 1.1 billion distinct
states and a full disk, and a 16-core, 128 GB droplet stopped clean at 377
million. So the wipe models now have one write (`MCWrite1`). The second
write only adds interleavings the model with no wipes already checks, and
both known wipe bugs still fail with one (in about 180,000 and 260,000
states). With one write, the wipe model checks clean in 400,345,394
distinct states (an hour and a half, 2026-10-29). The two-write model
(`RepWipe2.cfg`) is still walked at random: an hour of it, 3.67 billion
states, found nothing, and `check.sh` walks it for 10 minutes
(`WIPE_SECS`).

**Alarms** (`Alarms.tla`, 2026-10-30). An object's alarm lives in its
SQLite, so it moves with its history. A fleet also keeps an index of
alarms in the bucket, so a node can find a due alarm of an object nobody
is running. The claim, `AlarmFound`: every state the object could be
restored to has its alarm in the index. Otherwise that alarm never fires
until something else wakes the object. Replication is abstract here. Every
sealed state from the last acknowledged one on could come back, and a claim
restores any of them, which is more than the real protocol allows. So a
proof here holds there.

Planning the second wall turned up three ways the code could lose an
alarm. A key was deleted as soon as a commit moved the alarm off it, before
that commit was acknowledged, so a crash brought back the old state with no
key. A seal read the alarm mid transaction, not the committed one. And a
key was its due time alone, so a delete that timed out could land after
the same key was put again.

The fix. A seal waits for a key its owner put itself and saw land, never
one it only listed, since an older owner may be deleting that one. Each put
is a new key. A key goes only once a state is proven (an answer went out),
and only if no state from that one on has its due time, or the owner has
its own key for that time. Old owners keep acting until they crash, and
bucket calls land and answer in any order, or fail and land later, or
never. The code's rules are `combd/src/alarm_keys.rs`. Its test walks the
same world at random, 100,000 runs, and catches each old rule too.

662,907,659 distinct states (with symmetry), no errors (an hour and 20
minutes, 2026-10-30). Five known-bad
versions must fail:

| Bug | Caught by |
|---|---|
| delete a key once the committed alarm moves off it | AlarmFound |
| a seal reads the alarm mid transaction | AlarmFound |
| a seal counts a key it listed, not one it put | AlarmFound |
| a key is its due time alone | AlarmFound |
| before anything is proven, keep only the latest key | AlarmFound |

All five were in the code.

**Durable sends** (`Jobs.tla`, 2026-12-23). An object keeps a message with
its writes and sends it until it's answered. Two claims: a message its
sender heard was done has done its work in every state the receiver could
come back in (`NotLost`), and none does its work twice (`Once`). Each message
carries `low`, the id under which all of its sender's are finished, so the
receiver can forget those. The code is `combd/src/jobs.rs`; its test walks
the same world at random on real tables.

360,817 distinct states, no errors (seconds). Five known-bad versions must
fail:

| Bug | Caught by |
|---|---|
| a message leaves before its state is proven | NotLost |
| `low` is read from a state not yet proven | NotLost |
| the receiver answers before it's proven | NotLost |
| the receiver notes no ids | Once |
| the receiver forgets ids under `low`, but not `low` itself | Once |

**Stops** (`Stop.tla`, 2026-12-24). A `call` that gives up may ask for its
request to stop, and an object's may be on its way to another node by then.
The stop goes after it on the same links, each node marks a request that
still waits, and tells the node it passed it on to. The model checks that
once the stop has got as far as it goes, the request isn't running and never
will, that its caller gets one answer, and that a timeout without the option
ends nothing. Four broken versions must fail: no mark, a marked one passed
on all the same, a node that doesn't tell the next, and a stop that
overtakes its request. What it leaves out: a link or node that fails, where
the request may go on.

**Many at once** (`Many.tla`, 2026-12-24). An object with `max_concurrent`
takes other requests while one waits. A request runs in stretches, each a
transaction that commits before what it asked for goes out. Four claims:
nothing leaves, at a wait or at the end, that rests on a state the object
could still lose (`Gate`); a message answered as done has done all its work
(`NotLost`), and its last stretch never happens twice (`Once`); and an alarm
is there to fire until its handler is done (`AlarmKept`). A crash or a
takeover restores any state from the last proven one on, and a trap takes
only the cell's memory. A request may be stopped where it waits
(`stop_on_timeout`, or its time is up): it alone goes, and nothing more runs
for it. The first stretch may happen again: that's documented,
not claimed. The code is `combd/src/cells/many.rs`. In a fleet, what a
stretch lets out is an answer nobody waits for, to the ownership core
(`Event::Part` in `combd/src/own.rs`), and the simulator runs requests in
parts too.

9,007,828 distinct states, no errors (about a minute), and a bigger one,
with 9 requests, 12 commits and 4 crashes, walked at random (`ManyBig`,
`SIM_SECS`). Eight known-bad versions must fail:

| Bug | Caught by |
|---|---|
| a call leaves at its wait, before the state is proven | Gate |
| ...only from a stretch that wrote nothing | Gate |
| a stretch counts for whichever activation is current | Gate |
| the first stretch notes the message as done | NotLost |
| a repeat runs while the first is part-way | Once |
| the first stretch clears the alarm | AlarmKept |
| a stopped request goes on once its call is back | Once |
| a stop notes the message, and clears the alarm | AlarmKept |

Run `./check.sh` (needs Java; it fetches TLC 1.7.4 and checks its hash), or
`./check.sh Many Stop` for some of the models. The
whole run takes about four and a half hours: an hour for the model with no
wipes, an hour and a half for the wipe model, an hour and 20 minutes for
the alarms, and 10 minutes of random runs.

Not modeled yet: reads (they pass the same gate as writes), leases and
clocks (liveness only), many objects, and checkpoints of old epochs.
