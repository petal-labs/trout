//! Lexical lifetimes of pool-backed views.
//!
//! A view carries the lexical depth of its shortest-lived backing store. Depth zero is static
//! data or storage supplied by the caller. Lowering does not decide anything here: it records,
//! per function instance, a [`Tape`] of how views move between locals. [`solve`] then computes
//! what every instance retains of each parameter, in its result and in its other parameters,
//! and checks each tape against those summaries. A call therefore extends a lifetime only
//! through the arguments its callee really keeps, whatever the order functions are lowered in.
use super::*;

pub(super) type Id = u32;
/// Parameter sets are bit masks over the callee's MIR parameter positions. Positions past the
/// last bit share it, which only makes the analysis more conservative.
type Params = u128;
const LAST_BIT: usize = 127;

fn bit(param: usize) -> Params {
    1 << param.min(LAST_BIT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Site {
    file: usize,
    span: Span,
}

/// Where a view may point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Static,
    /// Storage owned by the lexical scope at this depth, and its name in the tape.
    Scope(usize, u32),
    Local(Id),
    /// Only what the `Err` of a local `Result` can hold.
    Failure(Id),
    /// A runtime pointer: it may lead anywhere a parameter does.
    AnyParam,
    /// A resource handle. A pool or another handle owns it, never the data it was made from.
    AnyOwner,
}

/// The `Result` variant a value is being wrapped in, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wrap {
    None,
    Ok,
    Err,
}

#[derive(Debug, Clone, Copy)]
enum Limit {
    /// The destination's own slot lives at this depth.
    Depth(usize),
    /// The destination is memory that this view points to.
    Backing(Id),
}

/// What a callee can write through one argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// Nothing that outlives the call can be reached: scalars and allocation regions.
    Opaque,
    /// A `mut` argument or capture, passed by address.
    Slot,
    /// A private copy. Only memory behind its views is shared with the caller.
    Copy,
}

#[derive(Debug, Clone)]
pub(super) struct Arg {
    pub(super) local: Option<Id>,
    pub(super) place: Place,
    pub(super) name: Option<String>,
}

impl Arg {
    pub(super) fn scalar() -> Self {
        Self {
            local: None,
            place: Place::Opaque,
            name: None,
        }
    }
}

/// How a value reaches its destination. A slice's own memory is tracked apart from the views
/// stored in it: writing an element reaches the first, never the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// The same pointers.
    Copy,
    /// Stored behind the destination's pointers.
    Inside,
    /// Possibly read from behind the source's pointers.
    Any,
    /// A value, such as text, with no memory that a view could be written to.
    Sealed,
}

#[derive(Debug)]
enum Op {
    /// A new stack slot: on a loop's next iteration it holds nothing from the last one.
    Fresh(Id),
    Flow {
        dst: Id,
        src: Origin,
        how: Flow,
        wrap: Wrap,
    },
    Check {
        src: Origin,
        limit: Limit,
        value: Option<String>,
        why: String,
        site: Site,
    },
    /// `src` is written to memory that `holder` points to.
    StoreThrough {
        holder: Origin,
        src: Origin,
    },
    Call {
        callee: String,
        name: String,
        args: Vec<Arg>,
        result: Option<Id>,
        site: Site,
    },
    /// Locals from this identifier on belong to one iteration.
    LoopStart(usize),
    LoopEnd,
}

/// The recorded view flow of one lowered function.
#[derive(Debug, Default)]
pub(super) struct Tape {
    export: String,
    name: String,
    ops: Vec<Op>,
    params: Vec<Id>,
    /// Parameters whose type has no writable memory that can hold a view.
    sealed: Params,
    /// Parameters that own no resource: plain data and views of it.
    unowning: Params,
    result: Option<Id>,
    /// Declared lexical depth of every local. Parameters are at zero.
    slots: Vec<usize>,
    /// Names of scope-owned storage, for diagnostics. Entry zero is unnamed.
    owners: Vec<String>,
}

#[derive(Default)]
pub(super) struct Regions {
    pub(super) scopes: Vec<Option<String>>,
    pub(super) file_owners: Vec<Vec<(String, MirOperand)>>,
    pub(super) file: usize,
    pub(super) at: Span,
    pub(super) expressions: BTreeMap<(usize, usize), Id>,
    /// Calls whose result already has an exact origin: summarized or inlined bodies.
    pub(super) resolved: BTreeSet<(usize, usize)>,
    /// Applies to the next value stored by type.
    pub(super) wrap: Option<Wrap>,
    ids: BTreeMap<String, Id>,
    tape: Tape,
}

impl Regions {
    pub(super) fn id(&mut self, local: &str) -> Id {
        if let Some(id) = self.ids.get(local) {
            return *id;
        }
        let id = self.tape.slots.len() as Id;
        self.tape.slots.push(0);
        self.ids.insert(local.into(), id);
        id
    }

    /// Registers a new stack slot owned by the current scope.
    pub(super) fn fresh(&mut self, local: &str) {
        let id = self.id(local);
        self.tape.slots[id as usize] = self.scopes.len();
        self.tape.ops.push(Op::Fresh(id));
    }

    /// Makes `name` another address of `local`: writes through either reach both.
    pub(super) fn alias(&mut self, name: &str, local: &str) {
        let id = self.id(local);
        self.ids.insert(name.into(), id);
    }

    pub(super) fn slot(&self, local: &str) -> usize {
        self.ids
            .get(local)
            .map_or(0, |id| self.tape.slots[*id as usize])
    }

    pub(super) fn origin(&self, local: &str) -> Origin {
        self.ids
            .get(local)
            .map_or(Origin::Static, |id| Origin::Local(*id))
    }

    /// Storage owned by the current lexical scope.
    pub(super) fn scope_origin(&mut self, owner: &str) -> Origin {
        let depth = self.scopes.len();
        self.scope_origin_at(depth, owner)
    }

    pub(super) fn scope_origin_at(&mut self, depth: usize, owner: &str) -> Origin {
        let owners = &mut self.tape.owners;
        let index = owners.iter().position(|o| o == owner).unwrap_or_else(|| {
            owners.push(owner.into());
            owners.len() - 1
        });
        Origin::Scope(depth, index as u32)
    }

    pub(super) fn mark(&mut self, local: &str, src: Origin) {
        let dst = self.id(local);
        self.flow(dst, src, Flow::Copy);
    }

    /// Like [`Self::mark`], for a value of a known type.
    pub(super) fn mark_value(&mut self, local: &str, src: Origin, holds_views: bool) {
        let dst = self.id(local);
        let how = if holds_views {
            Flow::Copy
        } else {
            Flow::Sealed
        };
        let wrap = self.wrap.take().unwrap_or(Wrap::None);
        if src != Origin::Static && src != Origin::Local(dst) {
            self.tape.ops.push(Op::Flow {
                dst,
                src,
                how,
                wrap,
            });
        }
    }

    fn flow(&mut self, dst: Id, src: Origin, how: Flow) {
        if src != Origin::Static && (src != Origin::Local(dst) || how == Flow::Any) {
            self.tape.ops.push(Op::Flow {
                dst,
                src,
                how,
                wrap: Wrap::None,
            });
        }
    }

    /// Records that nothing can be stored behind this parameter's views.
    pub(super) fn seal(&mut self, param: usize) {
        if param < LAST_BIT {
            self.tape.sealed |= bit(param);
        }
    }

    /// Records that no resource handle can belong to this parameter.
    pub(super) fn disown(&mut self, param: usize) {
        if param < LAST_BIT {
            self.tape.unowning |= bit(param);
        }
    }

    /// What the `Err` of a local `Result` can hold.
    pub(super) fn failure(&self, local: &str) -> Origin {
        match self.origin(local) {
            Origin::Local(id) => Origin::Failure(id),
            other => other,
        }
    }

    fn check(&mut self, src: Origin, limit: Limit, value: Option<String>, why: String) {
        if src != Origin::Static {
            let site = Site {
                file: self.file,
                span: self.at,
            };
            self.tape.ops.push(Op::Check {
                src,
                limit,
                value,
                why,
                site,
            });
        }
    }

    pub(super) fn check_depth(&mut self, src: Origin, depth: usize, why: &str) {
        self.check(src, Limit::Depth(depth), None, why.into());
    }

    /// Checks that `src` lives as long as the memory `holder` points to.
    pub(super) fn check_backing(&mut self, src: Origin, holder: &str, why: &str) {
        let limit = match self.origin(holder) {
            Origin::Local(id) => Limit::Backing(id),
            _ => Limit::Depth(0),
        };
        self.check(src, limit, None, why.into());
    }

    fn store_through(&mut self, holder: Origin, src: Origin) {
        if holder != Origin::Static && src != Origin::Static {
            self.tape.ops.push(Op::StoreThrough { holder, src });
            if let Origin::Local(id) = holder {
                self.flow(id, src, Flow::Inside);
            }
        }
    }

    pub(super) fn call(&mut self, callee: &str, name: &str, args: Vec<Arg>, result: Option<&str>) {
        let result = result.map(|r| self.id(r));
        let site = Site {
            file: self.file,
            span: self.at,
        };
        self.tape.ops.push(Op::Call {
            callee: callee.into(),
            name: name.rsplit("__").next().unwrap_or(name).into(),
            args,
            result,
            site,
        });
    }

    pub(super) fn loop_start(&mut self) {
        let inner = self.tape.slots.len();
        self.tape.ops.push(Op::LoopStart(inner));
    }

    pub(super) fn loop_end(&mut self) {
        self.tape.ops.push(Op::LoopEnd);
    }

    /// Follows raw addresses as they are emitted, so a primitive cannot lose an origin.
    pub(super) fn follow(&mut self, stmt: &MirStmt, locals: &BTreeMap<String, MirType>) {
        let pointer = |n: &str| {
            matches!(
                locals.get(n),
                Some(MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr)
            )
        };
        match stmt {
            MirStmt::LoadPtr { dst, base, .. } | MirStmt::PtrOffset { dst, base, .. } => {
                self.mark(dst, self.origin(base));
            }
            MirStmt::Assign {
                dst,
                val: MirOperand::Local(n),
            } if pointer(dst) => self.mark(dst, self.origin(n)),
            MirStmt::StorePtr {
                base,
                val: MirOperand::Local(n),
                ..
            } => {
                // A typed store says separately whether this is part of an `Err`.
                let dst = self.id(base);
                let src = self.origin(n);
                if src != Origin::Static && src != Origin::Local(dst) {
                    self.tape.ops.push(Op::Flow {
                        dst,
                        src,
                        how: Flow::Copy,
                        wrap: Wrap::Ok,
                    });
                }
            }
            MirStmt::PoolAllocU8 { pool, dst_ptr, .. }
            | MirStmt::PoolAllocI64 { pool, dst_ptr, .. }
            | MirStmt::PoolAllocF64 { pool, dst_ptr, .. } => {
                self.mark(dst_ptr, self.origin(pool));
            }
            MirStmt::Call { dst: Some(dst), .. } if pointer(dst) => {
                self.mark(dst, Origin::AnyParam);
            }
            _ => {}
        }
    }

    pub(super) fn finish(
        &mut self,
        export: &str,
        name: &str,
        params: &[MirParam],
        result: Option<&str>,
    ) -> Tape {
        let params = params.iter().map(|p| self.id(&p.name)).collect();
        let result = result.map(|r| self.id(r));
        let mut tape = std::mem::take(&mut self.tape);
        self.ids.clear();
        tape.export = export.into();
        tape.name = name.into();
        tape.params = params;
        tape.result = result;
        tape
    }
}

/// What an instance keeps of its parameters after it returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Summary {
    result: Params,
    /// Parameters whose memory the result may point to directly.
    result_memory: Params,
    /// Parameters reachable through the result's `Err`.
    result_failure: Params,
    /// Parameters whose views end up in parameter `i`'s own fields.
    slots: BTreeMap<usize, Params>,
    /// Parameters whose views are written to memory that parameter `i` points to.
    backing: BTreeMap<usize, Params>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Region {
    depth: usize,
    owner: u32,
    /// Parameters reachable through the value.
    params: Params,
    /// The subset whose memory it may point to directly.
    memory: Params,
    /// Depth of the longest-lived memory it may point to directly, where a write can land.
    outermost: Option<usize>,
    /// The same for memory reachable through stored views.
    outermost_inside: Option<usize>,
    /// The part of `depth`, `owner` and `params` that an `Err` inside the value accounts for.
    failure: Failure,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Failure {
    depth: usize,
    owner: u32,
    params: Params,
}

impl Failure {
    fn join(&mut self, other: Failure) {
        if other.depth > self.depth {
            self.depth = other.depth;
            self.owner = other.owner;
        }
        self.params |= other.params;
    }
}

fn outermost(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl Region {
    fn join(&mut self, other: Region) -> bool {
        let before = *self;
        if other.depth > self.depth {
            self.depth = other.depth;
            self.owner = other.owner;
        }
        self.params |= other.params;
        self.memory |= other.memory;
        self.outermost = outermost(self.outermost, other.outermost);
        self.outermost_inside = outermost(self.outermost_inside, other.outermost_inside);
        self.failure.join(other.failure);
        *self != before
    }

    fn flow(mut self, how: Flow) -> Self {
        match how {
            Flow::Copy => {}
            Flow::Inside => {
                self.memory = 0;
                self.outermost = None;
            }
            Flow::Any => {
                self.memory = self.params;
                self.outermost = self.outermost_inside;
                return self.opaque();
            }
            Flow::Sealed => {
                self.memory = 0;
                self.outermost = None;
                self.outermost_inside = None;
            }
        }
        self
    }

    /// Counts everything the value holds as part of its `Err`.
    fn opaque(mut self) -> Self {
        self.failure = Failure {
            depth: self.depth,
            owner: self.owner,
            params: self.params,
        };
        self
    }

    fn write_limit(&self) -> usize {
        self.outermost.unwrap_or(self.depth)
    }
}

struct Loop {
    start: usize,
    inner: usize,
    changed: bool,
}

struct Run<'a> {
    tape: &'a Tape,
    regions: Vec<Region>,
    declared: Vec<bool>,
    all_params: Params,
    /// Parameters whose views were written behind each parameter's own views.
    held: BTreeMap<usize, Params>,
    loops: Vec<Loop>,
    error: Option<LowerError>,
}

impl<'a> Run<'a> {
    fn new(tape: &'a Tape) -> Self {
        let mut regions = vec![Region::default(); tape.slots.len()];
        for (i, id) in tape.params.iter().enumerate() {
            let region = &mut regions[*id as usize];
            region.params |= bit(i);
            region.memory |= bit(i);
            region.outermost = Some(0);
            region.outermost_inside = Some(0);
            *region = region.opaque();
        }
        // The caller's out slot starts empty. It is not an input.
        if let Some(id) = tape.result {
            regions[id as usize] = Region::default();
        }
        Self {
            tape,
            declared: vec![false; regions.len()],
            regions,
            all_params: (0..tape.params.len()).map(bit).fold(0, |a, b| a | b),
            held: BTreeMap::new(),
            loops: Vec::new(),
            error: None,
        }
    }

    fn region(&self, origin: Origin) -> Region {
        let params = match origin {
            Origin::AnyOwner => self.all_params & !self.tape.unowning,
            _ => self.all_params,
        };
        match origin {
            Origin::Static => Region::default(),
            Origin::Failure(id) => {
                let Failure {
                    depth,
                    owner,
                    params,
                } = self.regions[id as usize].failure;
                Region {
                    depth,
                    owner,
                    params,
                    ..self.regions[id as usize]
                }
                .opaque()
            }
            Origin::Scope(depth, owner) => Region {
                depth,
                owner,
                outermost: Some(depth),
                outermost_inside: Some(depth),
                ..Region::default()
            }
            .opaque(),
            Origin::Local(id) => self.regions[id as usize],
            Origin::AnyParam | Origin::AnyOwner => Region {
                params,
                memory: params,
                outermost: Some(0),
                outermost_inside: Some(0),
                ..Region::default()
            }
            .opaque(),
        }
    }

    fn join(&mut self, id: Id, region: Region) {
        let i = id as usize;
        if self.regions[i].join(region) {
            for l in &mut self.loops {
                l.changed |= i < l.inner || !self.declared[i];
            }
        }
    }

    fn hold(&mut self, holders: Params, kept: Params) {
        let holders = holders & !self.tape.sealed;
        for i in (0..=LAST_BIT).filter(|i| holders >> i & 1 == 1) {
            let held = self.held.entry(i).or_default();
            if *held | kept != *held {
                *held |= kept;
                self.loops.iter_mut().for_each(|l| l.changed = true);
            }
        }
    }

    /// Adds everything reachable through the memory of parameters already in the set.
    fn reachable(&self, mut params: Params) -> Params {
        loop {
            let next = self
                .held
                .iter()
                .filter(|(i, _)| params >> **i & 1 == 1)
                .fold(params, |acc, (_, kept)| acc | kept);
            if next == params {
                return params;
            }
            params = next;
        }
    }

    fn check(&mut self, r: Region, limit: usize, value: Option<&str>, why: &str, site: Site) {
        if r.depth <= limit || self.error.is_some() {
            return;
        }
        let value = value.map_or(String::new(), |v| format!(" `{v}`"));
        let owner = match self.tape.owners.get(r.owner as usize).map(String::as_str) {
            Some(owner) if !owner.is_empty() => format!("it belongs to {owner}, and "),
            _ => String::new(),
        };
        let message =
            format!("pool-backed value{value} escapes its owner's lexical scope: {owner}{why}");
        self.error = Some(
            LowerError::new(message)
                .code(LowerError::LIFETIME)
                .or_at(site.file, site.span)
                .within(&self.tape.name),
        );
    }

    fn call(
        &mut self,
        name: &str,
        args: &[Arg],
        result: Option<Id>,
        site: Site,
        summary: Option<&Summary>,
    ) {
        let conservative;
        let summary = match summary {
            Some(s) => s,
            None => {
                let all = (0..args.len()).map(bit).fold(0, |a, b| a | b);
                let slots = (0..args.len())
                    .filter(|i| args[*i].place == Place::Slot)
                    .map(|i| (i, all))
                    .collect();
                conservative = Summary {
                    result: all,
                    result_memory: all,
                    result_failure: all,
                    slots,
                    backing: BTreeMap::new(),
                };
                &conservative
            }
        };
        let of = |run: &Self, i: usize| {
            args[i]
                .local
                .map_or(Region::default(), |id| run.regions[id as usize])
        };
        if let Some(result) = result {
            for i in (0..args.len()).filter(|i| summary.result & bit(*i) != 0) {
                let how = if summary.result_memory & bit(i) != 0 {
                    Flow::Any
                } else {
                    Flow::Inside
                };
                let mut region = of(self, i).flow(how).opaque();
                if summary.result_failure & bit(i) == 0 {
                    region.failure = Failure::default();
                }
                self.join(result, region);
            }
        }
        for (through, kept) in [(false, &summary.slots), (true, &summary.backing)] {
            for (into, from) in kept {
                let targets = if *into == LAST_BIT {
                    *into..args.len()
                } else {
                    *into..(*into + 1).min(args.len())
                };
                for j in targets {
                    let (Some(target), place) = (args[j].local, args[j].place) else {
                        continue;
                    };
                    if place == Place::Opaque {
                        continue;
                    }
                    for i in (0..args.len()).filter(|i| *i != j && from & bit(*i) != 0) {
                        let region = of(self, i);
                        let limit = match place {
                            Place::Slot => self.tape.slots[target as usize],
                            _ => of(self, j).write_limit(),
                        };
                        let holder = args[j].name.as_deref();
                        let why = match holder {
                            Some(h) => format!("`{name}` keeps it in `{h}`, which lives longer"),
                            None => format!("`{name}` keeps it in a value that lives longer"),
                        };
                        self.check(region, limit, args[i].name.as_deref(), &why, site);
                        if through {
                            self.hold(of(self, j).memory, region.params);
                            self.join(target, region.flow(Flow::Inside));
                        } else {
                            self.join(target, region.flow(Flow::Any));
                        }
                    }
                }
            }
        }
    }

    fn run(&mut self, summaries: &[Summary], index: &BTreeMap<&str, usize>) {
        let mut pc = 0;
        while let Some(op) = self.tape.ops.get(pc) {
            pc += 1;
            match op {
                Op::Fresh(id) => {
                    self.regions[*id as usize] = Region::default();
                    self.declared[*id as usize] = true;
                }
                Op::Flow {
                    dst,
                    src,
                    how,
                    wrap,
                } => {
                    let mut region = self.region(*src).flow(*how);
                    match wrap {
                        Wrap::None => {}
                        Wrap::Ok => region.failure = Failure::default(),
                        Wrap::Err => region = region.opaque(),
                    }
                    self.join(*dst, region);
                }
                Op::Check {
                    src,
                    limit,
                    value,
                    why,
                    site,
                } => {
                    let limit = match limit {
                        Limit::Depth(d) => *d,
                        Limit::Backing(id) => self.regions[*id as usize].write_limit(),
                    };
                    self.check(self.region(*src), limit, value.as_deref(), why, *site);
                }
                Op::StoreThrough { holder, src } => {
                    let (holder, src) = (self.region(*holder), self.region(*src));
                    self.hold(holder.memory, src.params);
                }
                Op::Call {
                    callee,
                    name,
                    args,
                    result,
                    site,
                } => {
                    let summary = index.get(callee.as_str()).map(|i| &summaries[*i]);
                    self.call(name, args, *result, *site, summary);
                }
                Op::LoopStart(inner) => self.loops.push(Loop {
                    start: pc,
                    inner: *inner,
                    changed: false,
                }),
                Op::LoopEnd => {
                    let l = self.loops.last_mut().expect("balanced loops");
                    if std::mem::take(&mut l.changed) {
                        pc = l.start;
                    } else {
                        self.loops.pop();
                    }
                }
            }
        }
    }

    fn summary(&self) -> Summary {
        let of = |id: Id| self.reachable(self.regions[id as usize].params);
        let kept = |entries: Vec<(usize, Params)>| {
            let mut out = BTreeMap::new();
            for (i, params) in entries {
                let params = params & !bit(i) | if i >= LAST_BIT { params & bit(i) } else { 0 };
                if params != 0 {
                    *out.entry(i.min(LAST_BIT)).or_default() |= params;
                }
            }
            out
        };
        Summary {
            result: self.tape.result.map_or(0, of),
            result_memory: self
                .tape
                .result
                .map_or(0, |id| self.regions[id as usize].memory),
            result_failure: self.tape.result.map_or(0, |id| {
                self.reachable(self.regions[id as usize].failure.params)
            }),
            slots: kept(
                self.tape
                    .params
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| Some(**id) != self.tape.result)
                    .map(|(i, id)| (i, self.regions[*id as usize].params))
                    .collect(),
            ),
            backing: kept(
                self.held
                    .iter()
                    .map(|(i, p)| (*i, self.reachable(*p)))
                    .collect(),
            ),
        }
    }
}

/// Computes every instance's summary to a fixed point, then reports the first escaping view in each.
pub(super) fn solve(tapes: &[Tape]) -> impl Iterator<Item = LowerError> + '_ {
    let index: BTreeMap<&str, usize> = tapes
        .iter()
        .enumerate()
        .map(|(i, t)| (t.export.as_str(), i))
        .collect();
    let mut callers = vec![BTreeSet::new(); tapes.len()];
    for (i, tape) in tapes.iter().enumerate() {
        for op in &tape.ops {
            if let Op::Call { callee, .. } = op
                && let Some(c) = index.get(callee.as_str())
            {
                callers[*c].insert(i);
            }
        }
    }
    let mut summaries = vec![Summary::default(); tapes.len()];
    // Instances are queued when first called, so callees tend to come last.
    let mut pending: BTreeSet<usize> = (0..tapes.len()).collect();
    while let Some(i) = pending.pop_last() {
        let mut run = Run::new(&tapes[i]);
        run.run(&summaries, &index);
        let summary = run.summary();
        if summary != summaries[i] {
            summaries[i] = summary;
            pending.extend(&callers[i]);
        }
    }
    tapes.iter().filter_map(move |tape| {
        let mut run = Run::new(tape);
        run.run(&summaries, &index);
        run.error
    })
}

/// A short source name for an argument, for diagnostics.
pub(super) fn value_name(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) => Some(n.clone()),
        ExprKind::SelfRef => Some("self".into()),
        ExprKind::Grouped(x) => value_name(x),
        ExprKind::Field { target, name } => Some(format!("{}.{name}", value_name(target)?)),
        _ => None,
    }
}

impl WorkspaceIndex {
    pub(super) fn contains_view(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::Str
            | ResolvedTy::Bytes
            | ResolvedTy::Slice(_)
            | ResolvedTy::Chunk
            | ResolvedTy::StackPool
            | ResolvedTy::Pool { .. }
            | ResolvedTy::DynSpec(_) => true,
            ResolvedTy::Struct { name, .. }
                if trout_check::linear_handle(name) || trout_check::thread_handle(name) =>
            {
                true
            }
            ResolvedTy::Struct { name, type_args } => self
                .struct_fields(name, type_args)
                .is_ok_and(|fields| fields.iter().any(|(_, t, _)| self.contains_view(t))),
            ResolvedTy::Enum { name, type_args } => {
                self.enum_variants(name, type_args).is_ok_and(|vs| {
                    vs.iter()
                        .any(|(_, _, fields)| fields.iter().any(|t| self.contains_view(t)))
                })
            }
            ResolvedTy::Tuple(ts) => ts.iter().any(|t| self.contains_view(t)),
            _ => false,
        }
    }

    /// Whether a resource handle can belong to a value of this type.
    pub(super) fn owns_resources(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::StackPool
            | ResolvedTy::Chunk
            | ResolvedTy::Pool { .. }
            | ResolvedTy::DynSpec(_) => true,
            ResolvedTy::Struct { name, .. }
                if trout_check::linear_handle(name) || trout_check::thread_handle(name) =>
            {
                true
            }
            ResolvedTy::Slice(elem) => self.owns_resources(elem),
            _ => self.any_part(ty, |t| self.owns_resources(t)),
        }
    }

    /// Whether a value of this type contains a `Result`.
    pub(super) fn holds_result(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::DynSpec(_) => true,
            ResolvedTy::Enum { name, .. } if name == "Result" => true,
            ResolvedTy::Slice(elem) | ResolvedTy::Pool { elem, .. } => self.holds_result(elem),
            _ => self.any_part(ty, |t| self.holds_result(t)),
        }
    }

    /// Whether `f` holds for a field or payload type. An unresolved layout counts as one.
    fn any_part(&self, ty: &ResolvedTy, f: impl Fn(&ResolvedTy) -> bool) -> bool {
        match ty {
            ResolvedTy::Struct { name, type_args } => self
                .struct_fields(name, type_args)
                .map_or(true, |fs| fs.iter().any(|(_, t, _)| f(t))),
            ResolvedTy::Enum { name, type_args } => self
                .enum_variants(name, type_args)
                .map_or(true, |vs| vs.iter().any(|(_, _, ts)| ts.iter().any(&f))),
            ResolvedTy::Tuple(ts) => ts.iter().any(f),
            _ => false,
        }
    }

    /// Whether memory behind a value of this type can be made to hold another view.
    pub(super) fn holds_views(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::Str | ResolvedTy::Bytes => false,
            ResolvedTy::Slice(elem) | ResolvedTy::Pool { elem, .. } => self.contains_view(elem),
            ResolvedTy::Struct { name, .. }
                if trout_check::linear_handle(name) || trout_check::thread_handle(name) =>
            {
                true
            }
            ResolvedTy::Struct { .. } | ResolvedTy::Enum { .. } | ResolvedTy::Tuple(_) => {
                self.any_part(ty, |t| self.holds_views(t))
            }
            _ => self.contains_view(ty),
        }
    }
}

impl FnLowerer<'_> {
    pub(super) fn value_region(&self, value: &LoweredVal) -> Origin {
        match value {
            LoweredVal::AggregatePtr { ptr_local, ty } if self.index.contains_view(ty) => {
                self.regions.origin(ptr_local)
            }
            _ => Origin::Static,
        }
    }

    /// The origin of an already lowered expression, or of the value a field is read from.
    fn owner_region(&self, e: &Expr) -> Origin {
        match &e.kind {
            ExprKind::SelfRef => self.variable_region("self"),
            ExprKind::Ident(n) => self.variable_region(n),
            ExprKind::Grouped(inner) | ExprKind::Field { target: inner, .. } => {
                self.owner_region(inner)
            }
            _ => self
                .regions
                .expressions
                .get(&(e.span.start, e.span.end))
                .map_or(Origin::Static, |id| Origin::Local(*id)),
        }
    }

    fn variable_region(&self, name: &str) -> Origin {
        self.vars
            .get(name)
            .map_or(Origin::Static, |b| self.regions.origin(&b.mir_name))
    }

    /// Like [`Self::owner_region`], but a field that cannot hold a view has no origin.
    pub(super) fn expression_region(&self, e: &Expr) -> Origin {
        match self.peek_expr_resolved_ty(e) {
            Some(ty) if !self.index.contains_view(&ty) => Origin::Static,
            _ => self.owner_region(e),
        }
    }

    /// Checks and records `value` being written to memory that `holder` points to.
    pub(super) fn store_through(&mut self, holder: &Expr, value: &LoweredVal, name: Option<&Expr>) {
        let src = self.value_region(value);
        if src == Origin::Static {
            return;
        }
        let dest = self.expression_region(holder);
        let limit = match dest {
            Origin::Local(id) => Limit::Backing(id),
            _ => Limit::Depth(0),
        };
        let why = match value_name(holder) {
            Some(n) => format!("it is stored in memory that `{n}` points to, which lives longer"),
            None => "it is stored in memory that lives longer".into(),
        };
        self.regions
            .check(src, limit, name.and_then(value_name), why);
        self.regions.store_through(dest, src);
    }

    pub(super) fn record_region(&mut self, e: &Expr, v: &LoweredVal) -> Result<(), LowerError> {
        let exact = self.regions.resolved.remove(&(e.span.start, e.span.end));
        if let ExprKind::Call { callee, args } = &e.kind
            && !exact
        {
            self.check_primitive_arguments(callee, args)?;
        }
        let LoweredVal::AggregatePtr { ptr_local, ty } = v else {
            return Ok(());
        };
        if !self.index.contains_view(ty) {
            return Ok(());
        }
        match &e.kind {
            ExprKind::ArrayLit(es) if !es.is_empty() => {
                let owner = self.regions.scope_origin("an array literal");
                self.regions.mark(ptr_local, owner);
            }
            ExprKind::StructLit { .. }
                if matches!(ty, ResolvedTy::Struct { name, .. }
                    if trout_check::linear_handle(name) || trout_check::thread_handle(name)) =>
            {
                self.regions.mark(ptr_local, Origin::AnyOwner);
            }
            ExprKind::Call { .. } if exact => {}
            ExprKind::Call { callee, args } => self.record_primitive(callee, args, ptr_local, ty),
            ExprKind::Bracket { target, .. } => {
                let owner = self.owner_region(target);
                let id = self.regions.id(ptr_local);
                self.regions.flow(id, owner, Flow::Any);
            }
            _ => {}
        }
        let id = self.regions.id(ptr_local);
        self.regions
            .expressions
            .insert((e.span.start, e.span.end), id);
        Ok(())
    }

    /// Runtime primitives have no body to summarize, so their result may hold any argument.
    fn record_primitive(&mut self, callee: &Expr, args: &[CallArg], dst: &str, ty: &ResolvedTy) {
        let callee = match &callee.kind {
            ExprKind::Bracket { target, .. } => target.as_ref(),
            _ => callee,
        };
        let first_only = matches!(&callee.kind, ExprKind::Path(p)
        if matches!(
            p.last_ident(),
            "from_bytes" | "from_str" | "from_lit" | "try_alloc" | "format" | "build_text"
        ) || matches!(
            p.display_str().as_str(),
            "core::chacha20_poly1305_seal"
                | "core::chacha20_poly1305_open"
                | "core::aes256_gcm_seal"
                | "core::aes256_gcm_open"
                | "core::x25519_diffie_hellman"
        ));
        let constructor = match &callee.kind {
            ExprKind::Path(p) if p.last_ident() == "fixed" => true,
            ExprKind::Path(p) if p.last_ident() == "try_reserve" => {
                !(self.index.owns_pool(&self.ret_ty) && self.index.owns_pool(ty))
            }
            _ => self.index.owns_pool(ty) && !self.index.owns_pool(&self.ret_ty),
        };
        if constructor {
            let owner = self.regions.scope_origin("");
            self.regions.mark(dst, owner);
            return;
        }
        let dst = self.regions.id(dst);
        // A new slice is the pool's memory. Its elements start as copies of the initializer.
        let slice = matches!(&callee.kind, ExprKind::Field { target, name }
        if matches!(name.as_str(), "alloc_slice" | "try_alloc_slice")
            && matches!(
                self.peek_expr_resolved_ty(target),
                Some(ResolvedTy::StackPool | ResolvedTy::Chunk)
            ));
        let how = if slice { Flow::Inside } else { Flow::Any };
        for a in args.iter().take(if first_only { 1 } else { usize::MAX }) {
            let src = self.owner_region(&a.expr);
            self.regions.flow(dst, src, how);
        }
        if !first_only {
            let src = self.owner_region(callee);
            self.regions.flow(dst, src, Flow::Any);
        }
    }

    fn check_primitive_arguments(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
    ) -> Result<(), LowerError> {
        let callee = match &callee.kind {
            ExprKind::Bracket { target, .. } => target.as_ref(),
            _ => callee,
        };
        // A collection retains inserted elements; their backing stores must
        // survive for at least as long as the collection's own storage.
        if let ExprKind::Field { target, name } = &callee.kind
            && matches!(name.as_str(), "try_push" | "try_insert" | "try_push_slice")
            && matches!(
                self.peek_expr_resolved_ty(target),
                Some(ResolvedTy::Pool { .. })
            )
        {
            let dest = self.expression_region(target);
            let limit = match dest {
                Origin::Local(id) => Limit::Backing(id),
                _ => Limit::Depth(0),
            };
            let holder = value_name(target).unwrap_or_else(|| "the pool".into());
            for arg in args {
                if name != "try_push_slice"
                    || matches!(self.peek_expr_resolved_ty(&arg.expr), Some(ResolvedTy::Slice(t)) if self.index.contains_view(&t))
                {
                    let src = self.expression_region(&arg.expr);
                    let why = format!("`{name}` keeps it in `{holder}`, which lives longer");
                    self.regions.check(src, limit, value_name(&arg.expr), why);
                    self.regions.store_through(dest, src);
                }
            }
        }
        // `core::set` checks and records the one element it writes.
        if matches!(&callee.kind, ExprKind::Path(p) if p.display_str() == "core::set") {
            return Ok(());
        }
        // Other primitives may keep any argument in a mutable aggregate that can hold views.
        // A stack-pool parameter only allocates in the given region.
        for arg in args.iter().filter(|a| a.mode == ParamMode::Mut) {
            let Some(ty) = self.peek_expr_resolved_ty(&arg.expr) else {
                continue;
            };
            let only_scalars = matches!(
                &ty,
                ResolvedTy::Str | ResolvedTy::Bytes | ResolvedTy::Slice(_)
            ) && !self.index.holds_views(&ty);
            if only_scalars
                || !self.index.contains_view(&ty)
                || matches!(ty, ResolvedTy::StackPool | ResolvedTy::Chunk)
                || matches!(&ty,ResolvedTy::Struct{name,..} if trout_check::linear_handle(name))
            {
                continue;
            }
            let ExprKind::Ident(n) = &arg.expr.kind else {
                continue;
            };
            let binding = self
                .vars
                .get(n)
                .ok_or_else(|| err("missing mutable binding"))?
                .mir_name
                .clone();
            let limit = Limit::Depth(self.regions.slot(&binding));
            for other in args {
                if other.span != arg.span {
                    let src = self.expression_region(&other.expr);
                    let why = format!("it is kept in `{n}`, which lives longer");
                    self.regions.check(src, limit, value_name(&other.expr), why);
                    let id = self.regions.id(&binding);
                    self.regions.flow(id, src, Flow::Any);
                    let holder = self.regions.origin(&binding);
                    self.regions.store_through(holder, src);
                }
            }
        }
        Ok(())
    }

    pub(super) fn records_resources(&self) -> bool {
        self.index
            .structs
            .keys()
            .any(|name| trout_check::linear_handle(name) || trout_check::thread_handle(name))
    }
    pub(super) fn own_stack_resources(&mut self, header: &str, cap: MirOperand) {
        if self.records_resources() {
            let base = self.resource_base(header);
            let extent = match cap {
                MirOperand::ConstI64(n) => MirOperand::ConstI64(n.max(1)),
                n => {
                    let empty = self.compare(n.clone(), MirCmp::Eq, MirOperand::ConstI64(0));
                    self.math(MirBinOp::Add, n, empty)
                }
            };
            self.regions
                .file_owners
                .last_mut()
                .unwrap()
                .push((base, extent));
        }
    }
    pub(super) fn drop_scopes_from(&mut self, depth: usize) {
        for i in (depth..self.regions.scopes.len()).rev() {
            if self.records_resources() {
                for (pool, extent) in self.regions.file_owners[i].clone().into_iter().rev() {
                    self.runtime_call(
                        "trout_rt_release_files",
                        MirType::Unit,
                        vec![
                            (MirOperand::Local(pool), MirType::PtrI64),
                            (extent, MirType::I64),
                        ],
                    );
                }
            }
            if let Some(owner) = self.regions.scopes[i].clone() {
                self.emit(MirStmt::Call {
                    dst: None,
                    callee: "trout_rt_vm_drop".into(),
                    args: vec![(MirOperand::Local(owner), MirType::PtrI64)],
                });
            }
        }
    }
}
