//! Work on several threads before selection asks for it.
//!
//! Selection visits inputs one at a time, because each one changes what the
//! next must provide. [`decode`] follows undefined names from the objects
//! through the archive indexes and decodes the members it reaches. [`choose`]
//! then selects the COMDAT groups of every decoded object. Both only guess:
//! selection still decides, and repeats the work for a missed or wrong guess.
use super::{ArchiveState, DECODED_PER_WORKER, Decoded, Member, Name, NameHasher, Renames};
use crate::elf::groups::Metadata;
use object::SymbolSection;
use std::collections::{BinaryHeap, HashSet};
use std::hash::BuildHasherDefault;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

/// `(size, archive, member)`, so that the largest member goes first.
type Job = (usize, usize, usize);
/// A decoded member with its archive and position.
type Done<'a> = (usize, usize, Metadata<'a>);

struct Search<'a, 's> {
    archives: Vec<&'s ArchiveState<'a>>,
    /// Whether a member is or was in the queue.
    claimed: Vec<Vec<AtomicBool>>,
    /// Names that the objects define, which need no member.
    defined: HashSet<Name<'a>, BuildHasherDefault<NameHasher>>,
    renames: &'s Renames<'a>,
    queue: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Default)]
struct Queue {
    jobs: BinaryHeap<Job>,
    /// The size of the members in `jobs`.
    bytes: usize,
    /// Jobs being decoded, which can still add others.
    running: usize,
}

/// Decode the members of `inputs` that the objects and `roots` lead to.
/// `modes` starts with whether an archive is taken whole.
pub(super) fn decode<'a>(
    inputs: &mut [Option<Decoded<'a>>],
    modes: &[(bool, bool)],
    roots: impl Iterator<Item = Name<'a>>,
    renames: &Renames<'a>,
) {
    let mut positions = Vec::new();
    let mut archives = Vec::new();
    let mut objects = Vec::new();
    for (position, input) in inputs.iter().enumerate() {
        match input {
            Some(Decoded::Archive(archive)) => {
                positions.push(position);
                archives.push(archive);
            }
            Some(Decoded::Object(object)) => objects.extend(&object.metadata),
            _ => {}
        }
    }
    if archives.is_empty() {
        return;
    }
    let claims = |archive: &&ArchiveState<'_>| {
        let members = archive.members.iter();
        members.map(|_| AtomicBool::new(false)).collect()
    };
    let defined = objects.iter().flat_map(|object| &object.symbols);
    let defined = defined.filter(|symbol| symbol.section != SymbolSection::Undefined);
    let defined = defined.filter_map(|symbol| *symbol.name.as_ref().ok()?);
    let search = Search {
        claimed: archives.iter().map(claims).collect(),
        defined: defined.map(Name::new).collect(),
        archives,
        renames,
        queue: Mutex::default(),
        changed: Condvar::new(),
    };
    let mut jobs = Vec::new();
    for (at, archive) in search.archives.iter().enumerate() {
        if modes[positions[at]].0 || archive.index.is_none() {
            jobs.extend((0..archive.members.len()).filter_map(|member| search.claim(at, member)));
        }
    }
    jobs.extend(roots.filter_map(|name| search.provider(name)));
    jobs.extend(objects.iter().flat_map(|object| search.providers(object)));
    search.queue.lock().expect("search queue").add(jobs);

    // Most links need few members, which one thread decodes sooner than
    // others would start.
    let mut done = search.work(true);
    if !search.queue.lock().expect("search queue").jobs.is_empty() {
        let workers = crate::parallel::available().min(crate::elf::MAX_WORKERS);
        let shared = Mutex::new(&mut done);
        crate::parallel::run(workers, &|| {
            let mut decoded = search.work(false);
            shared.lock().expect("decoded members").append(&mut decoded);
        });
    }
    for (archive, at, decoded) in done {
        let Some(Decoded::Archive(archive)) = &mut inputs[positions[archive]] else {
            unreachable!("the position of an archive");
        };
        if let Some(member) = &mut archive.members[at] {
            member.metadata = Some(decoded);
        }
    }
}

/// Select the groups of every decoded object, as if they were all needed in
/// input order.
pub(super) fn choose<'a>(inputs: &mut [Option<Decoded<'a>>], renames: &Renames<'a>) {
    let mut taken = HashSet::new();
    let mut members = Vec::new();
    let mut add = |member| {
        let member: &mut Member<'a> = member;
        if let Some(metadata) = &member.metadata {
            let names = metadata.signatures();
            let conflicts = names.clone().map(|name| taken.contains(name)).collect();
            taken.extend(names);
            members.push((member, conflicts));
        }
    };
    for input in inputs.iter_mut().flatten() {
        match input {
            Decoded::Archive(archive) => archive.members.iter_mut().flatten().for_each(&mut add),
            Decoded::Object(object) => add(object),
            Decoded::Library(_) => {}
        }
    }
    crate::elf::parallel_map(
        members,
        |(member, _)| member.bytes.len(),
        DECODED_PER_WORKER,
        // Selection repeats a failure in input order and reports it.
        |(member, conflicts)| drop(member.choose(conflicts, renames)),
    );
}

/// A job being decoded. The others wait for its end, even in a panic.
struct Running<'a, 's, 'q>(&'q Search<'a, 's>);
impl Drop for Running<'_, '_, '_> {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.0.queue.lock() {
            queue.running -= 1;
        }
        self.0.changed.notify_all();
    }
}

impl Queue {
    fn add(&mut self, jobs: Vec<Job>) {
        self.bytes += jobs.iter().map(|job| job.0).sum::<usize>();
        self.jobs.extend(jobs);
    }
}

impl<'a> Search<'a, '_> {
    /// Decode queued members until none is left or, for a thread that works
    /// `alone`, until enough wait for others.
    fn work(&self, alone: bool) -> Vec<Done<'a>> {
        let mut done = Vec::new();
        let mut queue = self.queue.lock().expect("search queue");
        while !alone || crate::parallel::workers(queue.bytes, DECODED_PER_WORKER) == 1 {
            if let Some((size, archive, at)) = queue.jobs.pop() {
                queue.bytes -= size;
                queue.running += 1;
                drop(queue);
                let running = Running(self);
                if let Some((member, jobs)) = self.member(archive, at) {
                    done.push((archive, at, member));
                    self.queue.lock().expect("search queue").add(jobs);
                }
                drop(running);
                queue = self.queue.lock().expect("search queue");
            } else if queue.running == 0 {
                break;
            } else {
                queue = self.changed.wait(queue).expect("search queue");
            }
        }
        done
    }

    /// Decode one member, and find the members that its undefined names need.
    fn member(&self, archive: usize, at: usize) -> Option<(Metadata<'a>, Vec<Job>)> {
        let member = self.archives[archive].members[at].as_ref()?;
        let metadata = Metadata::new(member.bytes).ok()?;
        let jobs = self.providers(&metadata).collect();
        Some((metadata, jobs))
    }

    /// The unclaimed members that the undefined names of an object need.
    fn providers(&self, object: &Metadata<'a>) -> impl Iterator<Item = Job> {
        let undefined = object.symbols.iter().filter(|symbol| {
            symbol.section == SymbolSection::Undefined && symbol.global && !symbol.weak
        });
        undefined.filter_map(|symbol| {
            let name = (*symbol.name.as_ref().ok()?)?;
            self.provider(Name::new(self.renames.get(name).copied().unwrap_or(name)))
        })
    }

    /// The first member that provides `name`, unless it was claimed before.
    fn provider(&self, name: Name<'a>) -> Option<Job> {
        if self.defined.contains(&name) {
            return None;
        }
        let (archive, member) = self.archives.iter().enumerate().find_map(|(at, archive)| {
            let providers = archive.index.as_ref()?.get(&name)?;
            Some((at, providers.first_available(None, &archive.members)?))
        })?;
        self.claim(archive, member)
    }

    fn claim(&self, archive: usize, member: usize) -> Option<Job> {
        // A job reads nothing that another thread writes before the claim.
        // Most names lead to a member that is already claimed. Reading first
        // leaves its cache line shared between the threads.
        let claimed = &self.claimed[archive][member];
        let claimed = claimed.load(Ordering::Relaxed) || claimed.swap(true, Ordering::Relaxed);
        let size = self.archives[archive].members[member].as_ref()?.bytes.len();
        (!claimed).then_some((size, archive, member))
    }
}
