//! What each step of create, update, archive and recovery does, in the engine's order. Decisions come from the
//! library's `decide` functions; a weakening removes one guard to show the guard is needed.

use loom_vcs_core::lanes::decide::area::{self, AreaEntry, Disposition, Logged, Naming};
use loom_vcs_core::lanes::decide::publish::{self, BUILD_ATTEMPTS};
use loom_vcs_core::lanes::decide::recovery::{self, Evidence, Recovery};
use loom_vcs_core::lanes::decide::{Found, Obstruction};
use loom_vcs_core::lanes::ids::GenId;
use loom_vcs_core::lanes::lane::PendingKind;

use super::Weakening;
use super::real_lane::as_lane;
use super::world::{CONFLICT, Content, LaneState, Op, Pending, Process, RetiredAt, Step, World};
use crate::ns::{Entry, Num, Place};

/// The step after `step` in the forward order of a publish of `kind`.
pub fn after(step: Step, kind: PendingKind, weak: Weakening) -> Step {
    use Step::*;
    let pending_after_act = weak == Weakening::PendingAfterAct;
    match step {
        MakeBuild if weak == Weakening::NoBuildFence => after(BuildFence, kind, weak),
        MakeBuild => BuildFence,
        BuildFence if pending_after_act => Act,
        BuildFence => WritePending,
        Save if kind == PendingKind::Archive && pending_after_act => Act,
        Save if kind == PendingKind::Archive => WritePending,
        Save => LogBuild,
        LogBuild => MakeBuild,
        WritePending if pending_after_act => Check,
        WritePending => Act,
        Act if pending_after_act => WritePending,
        Act => Check,
        Finish => WindowCapture,
        other => unreachable!("{other:?} has no fixed successor"),
    }
}

pub fn run(w: &mut World, weak: Weakening) {
    let p = w.process.clone().expect("a running process");
    let next = match p.at {
        Step::Cleanup => cleanup(w, weak),
        Step::Recover | Step::Check => observe(w, &p, weak),
        Step::Ready => ready(w, &p, weak),
        Step::Save => save(w, &p, weak),
        Step::LogBuild => log_build(w),
        Step::MakeBuild => make_build(w, &p, weak),
        Step::BuildFence => build_fence(w, &p, weak),
        Step::WritePending => write_pending(w, &p, weak),
        Step::Act => act(w, &p, weak),
        Step::Finish => finish(w, &p),
        Step::WindowCapture => window_capture(w),
        Step::SwapBack => {
            w.names.exchange(Place::Name, Place::Slot(p.building));
            Some(Step::Recover)
        }
        Step::RetireNext => retire_next(w, &p),
        Step::DropNext => drop_next(w, &p),
        Step::RenameBack => rename_back(w),
    };
    match next {
        Some(at) => w.process.as_mut().expect("still running").at = at,
        None => done(w),
    }
}

/// The operation is over: the next queued one may start. An obstructed one stays queued, for a fresh run once a person
/// clears what obstructs it.
fn done(w: &mut World) {
    w.process = None;
    if w.lane.obstruction.is_none() && !w.queue.is_empty() {
        w.queue.remove(0);
    }
}

fn cleanup(w: &mut World, weak: Weakening) -> Option<Step> {
    sweep(w, weak);
    if weak == Weakening::FindingsStop && !w.lane.foreign_found.is_empty() {
        return obstruct(w, Obstruction::ForeignInSlot);
    }
    let recovering = w.lane.pending.is_some();
    w.process.as_mut().expect("running").recovering = recovering;
    Some(if recovering { Step::Recover } else { Step::Ready })
}

/// Judges each entry in the copy's slots: a build no record names is recorded as abandoned, for a prune, and an entry
/// loom did not make is recorded as foreign.
fn sweep(w: &mut World, weak: Weakening) {
    let named = w.named_at_slots(weak != Weakening::NoNamedBuildRule);
    for (place, entry) in w.names.now() {
        let Place::Slot(n) = place else { continue };
        let logged = match (w.lane.build_log.contains(&n), entry == Entry::Gen(n)) {
            _ if weak == Weakening::NoBuildLog => Logged::SameIdentity,
            (false, _) => Logged::No,
            (true, true) => Logged::SameIdentity,
            (true, false) => Logged::OtherIdentity,
        };
        let naming = match named.get(&n) {
            None => Naming::Unnamed,
            Some(gens) if gens.iter().any(|g| entry == Entry::Gen(*g)) => Naming::Named,
            Some(_) => Naming::NamedOther,
        };
        match area::disposition(AreaEntry::Slot { generation: GenId(n.into()), logged }, naming) {
            Disposition::Abandoned => {
                // Recorded as loom's own, a foreign entry would be freed by the next prune.
                w.foreign_removed |= matches!(entry, Entry::Foreign(_));
                // A build a power cut could still undo is made durable before a record names it.
                if weak != Weakening::NoAbandonFence {
                    w.names.commit();
                }
                abandon(w, n);
            }
            Disposition::Foreign => {
                w.lane.foreign_found.insert(place);
            }
            Disposition::Keep => {}
            Disposition::Report => unreachable!("only prune-area entries are reported"),
        }
    }
}

/// A publish is over. After recovering an earlier run's publish, the operation itself runs, unless it is obstructed
/// or is a save, which defers.
fn finished(w: &mut World) -> Option<Step> {
    let obstructed = w.lane.obstruction.is_some();
    let process = w.process.as_mut().expect("running");
    if !process.recovering || obstructed || process.op == Op::Save {
        return None;
    }
    *process = Process {
        kind: kind_of(process.op),
        building: 0,
        build_attempts: 0,
        recovering: false,
        chained: false,
        finish_with: None,
        ..process.clone()
    };
    Some(Step::Cleanup)
}

fn found(entry: Option<Entry>, next: Option<Num>, prior: Option<Num>) -> Found {
    match entry {
        None => Found::Absent,
        Some(Entry::Gen(g)) if Some(g) == next => Found::Next,
        Some(Entry::Gen(g)) if Some(g) == prior => Found::Prior,
        Some(_) => Found::Foreign,
    }
}

/// Every decision rests on flushed names: a power cut after it cannot undo what it saw.
fn look(w: &mut World, weak: Weakening) {
    if weak != Weakening::NoFlushBeforeObserve {
        w.names.commit();
    }
}

/// What is at the copy's name, read for a decision: that read sees every take so far.
fn read_name(w: &mut World) -> Option<Entry> {
    w.taken_since_look = false;
    w.names.at(Place::Name)
}

/// Whether what the outside world had done by this look causes `obstruction`, at the place it names: a foreign entry
/// at the name, a take that left no generation of loom's there, a foreign entry in the pending record's slot or in
/// the slot being built, or an act undone since the record was written.
fn outside_caused(w: &World, obstruction: Obstruction) -> bool {
    let foreign_at = |place| matches!(w.names.at(place), Some(Entry::Foreign(_)));
    match obstruction {
        Obstruction::ForeignAtName => foreign_at(Place::Name),
        Obstruction::RootMissing => w.took_name && !matches!(w.names.at(Place::Name), Some(Entry::Gen(_))),
        Obstruction::ForeignInSlot => w.lane.pending.as_ref().is_some_and(|p| foreign_at(Place::Slot(p.slot))),
        Obstruction::SlotTaken => w.process.as_ref().is_some_and(|p| foreign_at(Place::Slot(p.building))),
        Obstruction::Contended => w.undone,
        _ => false,
    }
}

/// What is at the copy's name and in the pending record's slot, by identity.
fn evidence(w: &World, pending: &Pending) -> Evidence {
    let (next, prior) = (pending.next.map(|(g, _)| g), pending.prior.map(|(g, _)| g));
    Evidence {
        at_name: found(w.names.at(Place::Name), next, prior),
        in_slot: found(w.names.at(Place::Slot(pending.slot)), next, prior),
    }
}

fn observe(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    look(w, weak);
    read_name(w);
    let pending = w.lane.pending.clone().expect("a pending publish");
    let evidence = evidence(w, &pending);
    let decision = match recovery::decide(pending.kind, evidence) {
        _ if p.at == Step::Check && weak == Weakening::NoIdentityCheck => Recovery::Finish(None),
        decision => decision,
    };
    // A save only records: a recovery that acts on the copy is left for the next update, and the save defers.
    let acts = matches!(
        decision,
        Recovery::PublishAgain
            | Recovery::RenameAgain
            | Recovery::SwapBackThenRetireNext(_)
            | Recovery::RenameForeignBack
    );
    if p.op == Op::Save && acts {
        return None;
    }
    let process = w.process.as_mut().expect("running");
    process.kind = Some(pending.kind);
    process.building = pending.slot;
    Some(match decision {
        Recovery::Finish(obstruction) => {
            process.finish_with = obstruction;
            w.excused = obstruction.is_some_and(|o| outside_caused(w, o));
            Step::Finish
        }
        Recovery::PublishAgain | Recovery::RenameAgain => return act_again(w, Step::Act),
        Recovery::RetireNext(o) => {
            process.finish_with = Some(o);
            w.excused = outside_caused(w, o);
            Step::RetireNext
        }
        Recovery::DropNext => Step::DropNext,
        Recovery::SwapBackThenRetireNext(_) => return act_again(w, Step::SwapBack),
        Recovery::RenameForeignBack => return act_again(w, Step::RenameBack),
        Recovery::Refuse(o) => return obstruct(w, o),
    })
}

/// An act is done again at most once per pending record: one that another process keeps undoing leaves the publish
/// pending, for the next operation.
fn act_again(w: &mut World, step: Step) -> Option<Step> {
    let process = w.process.as_mut().expect("running");
    if process.reacted.contains(&step) {
        return obstruct(w, Obstruction::Contended);
    }
    process.reacted.push(step);
    Some(step)
}

/// Records what stops the operation, judged at the look that found it.
fn obstruct(w: &mut World, obstruction: Obstruction) -> Option<Step> {
    w.excused = outside_caused(w, obstruction);
    w.lane.obstruction = Some(obstruction);
    None
}

fn ready(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    // A save reads the live generation wherever it is.
    if p.kind.is_none() {
        return Some(Step::Save);
    }
    look(w, weak);
    match (p.op, w.lane.state) {
        // A create's rename never replaces: a build made while the name is taken would only retire again.
        (Op::Create, LaneState::Reserved) if read_name(w).is_some() => {
            return obstruct(w, Obstruction::ForeignAtName);
        }
        (Op::Create, LaneState::Reserved) => return Some(Step::LogBuild),
        (Op::Create, LaneState::Active) | (Op::Archive, LaneState::Archived) => return finished(w),
        (Op::Create, LaneState::Archived) => return obstruct(w, Obstruction::NotActive),
        (Op::Archive, LaneState::Reserved) => {
            // Recovery ran first: nothing is pending, and what the create built is retired or recorded as abandoned.
            w.lane.state = LaneState::Archived;
            w.closed_reserved = true;
            return finished(w);
        }
        (Op::Update, state) if state != LaneState::Active => return obstruct(w, Obstruction::NotActive),
        _ => {}
    }
    let live = w.lane.live.map(|(g, _)| g);
    let at_name = found(read_name(w), None, live);
    if let Err(o) = publish::check_ready(&as_lane(&w.lane), at_name) {
        return obstruct(w, o);
    }
    Some(Step::Save)
}

/// Carries the live generation's edits and what was written into retired generations, then decides whether there is
/// anything to publish.
fn save(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    if let Some((g, seen)) = w.lane.live {
        let read = w.content[&g];
        if read.value != seen {
            w.lane.tree = carry(w.lane.tree, seen, read.value);
            w.lane.live = Some((g, read.value));
            w.content.get_mut(&g).expect("read").written = false;
        }
    }
    capture_retired(w);
    // A save ends here: it publishes no generation.
    let kind = p.kind?;
    if kind == PendingKind::Archive {
        w.process.as_mut().expect("running").building = w.next_number;
        w.next_number += 1;
    } else if w.lane.live.is_some_and(|(_, seen)| seen == w.lane.tree) {
        // Nothing to publish ends this publish; after a recovered one, the operation itself still runs.
        w.asked = Some(w.lane.tree);
        return finished(w);
    }
    Some(after(Step::Save, kind, weak))
}

/// A capture applied to the change: the change's value unless the capture moved it, and both when both moved.
pub fn carry(head: u8, base: u8, captured: u8) -> u8 {
    match () {
        _ if captured == base || captured == head => head,
        _ if head == base => captured,
        _ => CONFLICT,
    }
}

fn log_build(w: &mut World) -> Option<Step> {
    let n = w.next_number;
    w.next_number += 1;
    w.lane.build_log.insert(n);
    w.process.as_mut().expect("running").building = n;
    Some(Step::MakeBuild)
}

/// Makes the build in its slot. A slot something else took costs one number; after a few, the copy is left as it was.
fn make_build(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    if !w.names.make(Place::Slot(p.building), Entry::Gen(p.building)) {
        let process = w.process.as_mut().expect("running");
        process.build_attempts += 1;
        if process.build_attempts == BUILD_ATTEMPTS {
            return obstruct(w, Obstruction::SlotTaken);
        }
        return Some(Step::LogBuild);
    }
    w.content.insert(p.building, Content { value: w.lane.tree, flushed: false, written: false });
    Some(after(Step::MakeBuild, publishing(p), weak))
}

fn build_fence(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    w.content.get_mut(&p.building).expect("built").flushed = true;
    w.names.commit();
    Some(after(Step::BuildFence, publishing(p), weak))
}

/// Records the publish, only while the change still has the tree that was built; otherwise the build is removed and
/// the publish starts over from the change.
fn write_pending(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    let built = (p.building, w.content.get(&p.building).map_or(w.lane.tree, |c| c.value));
    let kind = publishing(p);
    let moved = kind != PendingKind::Archive && built.1 != w.lane.tree;
    if moved && weak != Weakening::NoTargetCheck {
        abandon(w, p.building);
        let process = w.process.as_mut().expect("running");
        process.rebuilds += 1;
        process.build_attempts = 0;
        return Some(if p.op == Op::Create { Step::Ready } else { Step::Save });
    }
    if kind != PendingKind::Archive {
        w.asked = Some(w.lane.tree);
    }
    w.process.as_mut().expect("running").reacted.clear();
    w.undone = false;
    w.lane.pending = Some(match kind {
        PendingKind::Create => Pending { kind, slot: p.building, next: Some(built), prior: None },
        PendingKind::Update => Pending { kind, slot: p.building, next: Some(built), prior: w.lane.live },
        PendingKind::Archive => Pending { kind, slot: p.building, next: None, prior: w.lane.live },
    });
    Some(after(Step::WritePending, kind, weak))
}

fn act(w: &mut World, p: &Process, weak: Weakening) -> Option<Step> {
    match publishing(p) {
        PendingKind::Create => w.names.rename(Place::Slot(p.building), Place::Name),
        PendingKind::Update => w.names.exchange(Place::Name, Place::Slot(p.building)),
        PendingKind::Archive => w.names.rename(Place::Name, Place::Slot(p.building)),
    };
    if weak == Weakening::PendingAfterAct && w.lane.pending.is_none() {
        return Some(Step::WritePending);
    }
    Some(Step::Check)
}

fn finish(w: &mut World, p: &Process) -> Option<Step> {
    let pending = w.lane.pending.take().expect("pending");
    w.process.as_mut().expect("running").reacted.clear();
    found_at_finish(w, p);
    if let Some((g, seen)) = pending.prior {
        w.lane.retired.insert(g, RetiredAt { seen, slot: pending.slot, carry: true });
    }
    match pending.kind {
        PendingKind::Create => {
            w.lane.state = LaneState::Active;
            w.lane.live = pending.next;
            finished(w)
        }
        PendingKind::Update => {
            w.lane.live = pending.next;
            Some(Step::WindowCapture)
        }
        PendingKind::Archive => {
            w.lane.state = LaneState::Archived;
            w.lane.live = None;
            finished(w)
        }
    }
}

/// Captures the retired generations once more: writes that landed during the publish window go into the change, and
/// the operation publishes once more, at most once; a save, which builds nothing, never does.
fn window_capture(w: &mut World) -> Option<Step> {
    let carried = capture_retired(w);
    let process = w.process.as_mut().expect("running");
    if !carried || process.chained || w.lane.obstruction.is_some() || process.op == Op::Save {
        return finished(w);
    }
    process.chained = true;
    process.kind = Some(PendingKind::Update);
    Some(Step::Ready)
}

/// Carries what was written into each retired generation since its last capture. Returns whether any was.
fn capture_retired(w: &mut World) -> bool {
    let changed: Vec<(Num, RetiredAt, u8)> = w
        .lane
        .retired
        .iter()
        .filter(|(_, r)| r.carry)
        .filter_map(|(g, r)| w.content.get(g).filter(|c| c.value != r.seen).map(|c| (*g, *r, c.value)))
        .collect();
    for (g, retired, value) in &changed {
        w.lane.tree = carry(w.lane.tree, retired.seen, *value);
        w.lane.retired.insert(*g, RetiredAt { seen: *value, ..*retired });
        w.content.get_mut(g).expect("read").written = false;
    }
    !changed.is_empty()
}

/// Records a build in its own slot that no lane names as abandoned: a prune saves it to a backup, then frees it.
fn abandon(w: &mut World, n: Num) {
    let seen = w.content.get(&n).map_or(0, |c| c.value);
    w.lane.retired.insert(n, RetiredAt { seen, slot: n, carry: false });
}

fn retire_next(w: &mut World, p: &Process) -> Option<Step> {
    let pending = w.lane.pending.take().expect("pending");
    w.process.as_mut().expect("running").reacted.clear();
    if let Some((g, seen)) = pending.next {
        w.lane.retired.insert(g, RetiredAt { seen, slot: pending.slot, carry: true });
    }
    found_at_finish(w, p);
    finished(w)
}

/// What a publish found as it finished: a finding when it was recovered, the operation's outcome otherwise.
fn found_at_finish(w: &mut World, p: &Process) {
    if p.recovering {
        w.recovered = p.finish_with;
    } else {
        // Judged at the look that decided the finish.
        w.lane.obstruction = p.finish_with;
    }
}

/// The build left loom's area before the act: the publish is dropped, and the operation runs from the start; a save
/// defers.
fn drop_next(w: &mut World, p: &Process) -> Option<Step> {
    w.lane.pending = None;
    if p.op == Op::Save {
        return None;
    }
    let process = w.process.as_mut().expect("running");
    process.reacted.clear();
    process.kind = kind_of(p.op);
    process.building = 0;
    process.build_attempts = 0;
    Some(Step::Cleanup)
}

pub fn kind_of(op: Op) -> Option<PendingKind> {
    match op {
        Op::Create => Some(PendingKind::Create),
        Op::Update => Some(PendingKind::Update),
        Op::Archive => Some(PendingKind::Archive),
        Op::Save => None,
    }
}

/// The kind of the publish a step past the save belongs to: a save stops before any.
fn publishing(p: &Process) -> PendingKind {
    p.kind.expect("a save publishes no generation")
}

fn rename_back(w: &mut World) -> Option<Step> {
    let slot = w.lane.pending.as_ref().expect("an archive pending").slot;
    w.names.rename(Place::Slot(slot), Place::Name);
    Some(Step::Recover)
}

/// Whether a person may abandon the copy, as the engine allows: a pending publish recovery refuses, or, with none
/// pending, a copy that is not archived and whose live generation is not at its name.
pub fn may_abandon(w: &World) -> bool {
    if w.lane.state == LaneState::Archived {
        return false;
    }
    match &w.lane.pending {
        Some(pending) => matches!(recovery::decide(pending.kind, evidence(w, pending)), Recovery::Refuse(_)),
        None => found(w.names.at(Place::Name), None, w.lane.live.map(|(g, _)| g)) != Found::Prior,
    }
}

/// A person abandons what no operation can finish. Nothing moves: the area is swept, the pending record is dropped,
/// a generation of loom's found by identity in its slot is retired there, and with none of loom's at the name the copy
/// is archived. The operation that stopped is given up.
pub fn abandon_copy(w: &mut World, weak: Weakening) {
    sweep(w, weak);
    let (at_name, in_slot) = match &w.lane.pending {
        Some(pending) => {
            let evidence = evidence(w, pending);
            (evidence.at_name, evidence.in_slot)
        }
        None => (found(w.names.at(Place::Name), None, w.lane.live.map(|(g, _)| g)), Found::Absent),
    };
    if at_name == Found::Foreign {
        w.lane.foreign_found.insert(Place::Name);
    }
    if let Some(pending) = w.lane.pending.take() {
        let in_place = match in_slot {
            Found::Next => pending.next,
            Found::Prior => pending.prior,
            Found::Absent | Found::Foreign => None,
        };
        if let Some((g, seen)) = in_place {
            w.lane.retired.insert(g, RetiredAt { seen, slot: pending.slot, carry: true });
        }
        if at_name == Found::Next {
            w.lane.live = pending.next;
        }
    }
    if !matches!(at_name, Found::Next | Found::Prior) {
        w.lane.state = LaneState::Archived;
        w.lane.live = None;
    }
    w.lane.obstruction = None;
    w.queue.clear();
    w.abandoned = true;
}
