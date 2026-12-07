//! Proves LEZ v0.4.1's private transactions (same circuit, same guest images, same succinct
//! receipt) on a schedule of our own.
//!
//! LEZ proves each guest the moment it runs, then the circuit's segments, its keccak proofs and
//! the recursion proofs one after another, so the GPU waits through every CPU-only phase. Here
//! every guest and the circuit execute first (the circuit's `env::verify` only needs the guests'
//! claims), then all proofs run from one dependency graph on two threads that share the GPU: a
//! po2-19 segment runs alone or beside a small segment (it needs most of the 8 GB), anything else
//! in pairs, the job with the longest chain behind it first.
//!
//! It plugs in under LEZ as risc0's default prover (`install`; our risc0-zkvm has the hook), so
//! LEZ's `execute_and_prove` and the wallet run unchanged: a guest LEZ asks to prove is only
//! executed, and its session kept for the circuit's proof, which proves everything.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{Condvar, Mutex},
    time::Instant,
};

use anyhow::{Context as _, anyhow, bail, ensure};
use lee::PRIVACY_PRESERVING_CIRCUIT_ELF;
use risc0_zkvm::{
    Assumption, ExecutorEnv, ExecutorImpl, ExitCode, FakeReceipt, InnerReceipt, MaybePruned, Output,
    PreflightResults, ProveInfo, ProveKeccakRequest, Prover, ProverOpts, Receipt, ReceiptClaim,
    ReceiptKind, Segment, SegmentReceipt, Session, SuccinctReceipt, Unknown, VerifierContext,
    get_prover_server,
    sha::{Digest, Digestible},
};

/// Whether segment proofs run on the GPU: Apple silicon with a Tier-2 Metal device (else the CPU,
/// with a one-time note on stderr), unless `R0_DISABLE_METAL=1`.
pub fn gpu() -> bool {
    risc0_circuit_rv32im::prove::metal_lane_selected()
}

/// Builds the GPU pipelines now, off the caller's thread: the first proof after a build or an
/// install otherwise spends ~60 s on them (M1; macOS caches them after). For long-lived hosts (the
/// Basecamp module); a no-op without a GPU or in dev mode.
pub fn warm_up() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if gpu() && !ProverOpts::default().dev_mode() {
        std::thread::Builder::new().name("bosphorus-gpu-warm-up".into()).spawn(risc0_metal::warm_up).ok();
    }
}

/// Makes this schedule risc0's default prover for the process. Dev mode (fake proofs) and
/// `BOSPHORUS_LEZ_PROVE=1` (LEZ's own schedule, for comparisons) still get risc0's.
pub fn install() {
    risc0_zkvm::set_default_prover_hook(|| {
        let lez = ProverOpts::default().dev_mode() || std::env::var("BOSPHORUS_LEZ_PROVE").is_ok_and(|v| v == "1");
        (!lez).then(|| Rc::new(Schedule) as Rc<dyn Prover>)
    });
}

thread_local! {
    /// The guests executed for the circuit LEZ proves next on this thread (LEZ proves a private
    /// part on one thread: guests as they run, then the circuit).
    static GUESTS: RefCell<Vec<Session>> = const { RefCell::new(Vec::new()) };
}

struct Schedule;

impl Prover for Schedule {
    fn get_name(&self) -> String {
        "bosphorus".into()
    }

    fn prove_with_ctx(&self, env: ExecutorEnv<'_>, ctx: &VerifierContext, elf: &[u8], opts: &ProverOpts) -> anyhow::Result<ProveInfo> {
        if elf == PRIVACY_PRESERVING_CIRCUIT_ELF {
            ensure!(opts.receipt_kind == ReceiptKind::Succinct, "the circuit is proven succinct");
            return prove_circuit(env, elf);
        }
        // LEZ proves its guests with `prove(env, elf)`, i.e. risc0's default (composite) options.
        if opts.receipt_kind == ReceiptKind::Composite {
            return execute_guest(env, elf);
        }
        get_prover_server(opts)?.prove_with_ctx(env, ctx, elf)
    }

    fn compress(&self, opts: &ProverOpts, receipt: &Receipt) -> anyhow::Result<Receipt> {
        get_prover_server(opts)?.compress(opts, receipt)
    }
}

/// Executes a guest and keeps its session; LEZ gets its claim and journal as a fake receipt,
/// which is all it reads before adding it to the circuit's env as an assumption (the executor
/// matches assumptions by claim digest).
fn execute_guest(env: ExecutorEnv<'_>, elf: &[u8]) -> anyhow::Result<ProveInfo> {
    let session = ExecutorImpl::from_elf(env, elf)?.run()?;
    let claim = session.claim()?;
    let journal = session.journal.as_ref().map(|journal| journal.bytes.clone()).unwrap_or_default();
    let stats = session.stats();
    GUESTS.with(|guests| guests.borrow_mut().push(session));
    Ok(ProveInfo::new(Receipt::new(InnerReceipt::Fake(FakeReceipt::new(claim)), journal), stats))
}

fn prove_circuit(env: ExecutorEnv<'_>, elf: &[u8]) -> anyhow::Result<ProveInfo> {
    let guests = GUESTS.with(|guests| std::mem::take(&mut *guests.borrow_mut()));
    let mut circuit = ExecutorImpl::from_elf(env, elf)?.run()?;
    let requests = std::mem::take(&mut circuit.pending_keccaks);
    let stats = circuit.stats();
    // LEZ keeps only the outermost context of an error: the rest goes to stderr.
    let receipt = prove(circuit, guests, requests).inspect_err(|e| eprintln!("[bosphorus-prover] {e:#}"))?;
    Ok(ProveInfo::new(receipt, stats))
}

// The schedule.

enum Job {
    /// CPU only: the segment's trace.
    Preflight(usize),
    /// The segment proof (witness, commits, constraints, FRI), from its preflight.
    Segment(usize),
    Keccak(usize),
    /// Two keccak receipts (or unions of them) into one.
    Union,
    Lift,
    Join,
    Resolve,
}

enum Product {
    Preflight(PreflightResults),
    Segment(SegmentReceipt),
    Claim(SuccinctReceipt<ReceiptClaim>),
    Unknown(SuccinctReceipt<Unknown>),
}

struct Node {
    job: Job,
    deps: Vec<usize>,
    /// Estimated seconds, for the critical-path order.
    cost: f64,
    /// Runs with no other GPU job but light ones (a po2-19 segment).
    exclusive: bool,
    /// Small enough to run beside an exclusive job (a segment up to po2 17, ~1 GB; a small keccak).
    light: bool,
    cpu_only: bool,
}

struct Work {
    segments: Vec<Segment>,
    /// For a session's last segment: the output its claim carries (journal, assumptions).
    outputs: Vec<Option<Output>>,
    requests: Vec<ProveKeccakRequest>,
    nodes: Vec<Node>,
}

impl Work {
    fn add(&mut self, job: Job, deps: Vec<usize>, cost: f64, exclusive: bool, cpu_only: bool) -> usize {
        self.nodes.push(Node { job, deps, cost, exclusive, light: false, cpu_only });
        self.nodes.len() - 1
    }

    /// Preflight, prove and lift each segment of `session`, joined left to right; returns the
    /// node with the session's succinct receipt.
    fn session(&mut self, session: &Session, assumptions: Vec<Assumption>) -> anyhow::Result<usize> {
        let count = session.segments.len();
        ensure!(count > 0, "session is empty");
        let mut joined = None;
        for (i, segment_ref) in session.segments.iter().enumerate() {
            let segment = segment_ref.resolve()?;
            // A po2-19 segment proof peaks at ~4 GB of GPU memory, a recursion proof at ~1.4 GB.
            let (po2, s) = (segment.po2(), self.segments.len());
            let output = (i + 1 == count).then(|| Output {
                journal: MaybePruned::Pruned(session.journal.as_ref().map(|j| j.digest()).unwrap_or(Digest::ZERO)),
                assumptions: assumptions.clone().into(),
            });
            self.segments.push(segment);
            self.outputs.push(output);
            let scale = (1u64 << po2) as f64 / (1u64 << 19) as f64;
            let preflight = self.add(Job::Preflight(s), vec![], 0.1 * scale, false, true);
            let proof = self.add(Job::Segment(s), vec![preflight], 7.5 * scale + 0.3, po2 >= 19, false);
            self.nodes[proof].light = po2 <= light_po2();
            let lift = self.add(Job::Lift, vec![proof], 1.9, false, false);
            joined = Some(match joined {
                None => lift,
                Some(left) => self.add(Job::Join, vec![left, lift], 1.9, false, false),
            });
        }
        Ok(joined.unwrap())
    }

    /// The keccak proofs, unioned as risc0's prover does (`MerkleMountainAccumulator<UnionPeak>`
    /// in `prover_impl.rs`): the same tree shape gives the root claim the circuit assumed.
    fn keccak_root(&mut self) -> Option<usize> {
        let mut peaks: std::collections::VecDeque<(usize, u32)> = Default::default();
        for r in 0..self.requests.len() {
            let keccak = self.add(Job::Keccak(r), vec![], 2.0, false, false);
            // Up to po2 15 (32k rows) it fits beside a po2-19 segment, off the critical path.
            self.nodes[keccak].light = self.requests[r].po2 <= 15 && light_po2() > 0;
            let mut to_add = (keccak, 0);
            while let Some(&(older, height)) = peaks.back()
                && height == to_add.1
            {
                peaks.pop_back();
                to_add = (self.add(Job::Union, vec![to_add.0, older], 1.9, false, false), height + 1);
            }
            peaks.push_back(to_add);
        }
        let (mut root, _) = peaks.pop_front()?;
        for (peak, _) in peaks {
            root = self.add(Job::Union, vec![root, peak], 1.9, false, false);
        }
        Some(root)
    }
}

/// The largest segment po2 that runs beside a po2-19 segment, with a keccak proof up to po2 15
/// (`R0_LIGHT_PO2`). By default nothing does: on risc0 3.1 the borrow took 46.2 s so, 62.4 s with
/// po2-17 segments alongside (M1 Air, 8 GB: a po2-19 segment needs most of it).
fn light_po2() -> usize {
    std::env::var("R0_LIGHT_PO2").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn prove(circuit: Session, guests: Vec<Session>, requests: Vec<ProveKeccakRequest>) -> anyhow::Result<Receipt> {
    let journal = circuit.journal.clone().ok_or_else(|| anyhow!("circuit has no journal: {:?}", circuit.exit_code))?;
    ensure!(circuit.exit_code == ExitCode::Halted(0), "circuit exited with {:?}", circuit.exit_code);
    let mut work = Work { segments: vec![], outputs: vec![], requests, nodes: vec![] };
    let assumptions: Vec<Assumption> = circuit.assumptions.iter().map(|(a, _)| a.clone()).collect();
    let conditional = work.session(&circuit, assumptions.clone())?;
    let mut by_claim = HashMap::new();
    for guest in &guests {
        let claim = guest.claim()?.digest();
        // Only what the circuit assumes: a failed attempt may have left other guests behind.
        if assumptions.iter().any(|a| a.claim == claim) && !by_claim.contains_key(&claim) {
            let node = work.session(guest, vec![])?;
            by_claim.insert(claim, node);
        }
    }
    let keccak = work.keccak_root();
    // Resolve the assumptions in the order the circuit's claim lists them, as risc0 does. The
    // keccak proofs are one assumption, their union root; it's the one no guest claims.
    let mut resolved = conditional;
    let mut keccak_used = false;
    for assumption in &assumptions {
        let receipt = match (by_claim.get(&assumption.claim), keccak) {
            (Some(&node), _) => node,
            (None, Some(node)) if !keccak_used => {
                keccak_used = true;
                node
            }
            _ => bail!("no proof for the circuit's assumption {assumption:?}"),
        };
        resolved = work.add(Job::Resolve, vec![resolved, receipt], 1.9, false, false);
    }
    let lanes = std::env::var("R0_LANES").ok().and_then(|v| v.parse().ok()).unwrap_or(2usize).max(1);
    let Product::Claim(mut final_receipt) = run(&work, lanes, resolved)? else { unreachable!() };
    // As LEZ's receipts (risc0's prove_with_opts): the final claim holds the journal itself.
    if let MaybePruned::Value(claim) = &mut final_receipt.claim
        && let MaybePruned::Value(Some(output)) = &mut claim.output
    {
        let full = MaybePruned::Value(journal.bytes.clone());
        ensure!(full.digest() == output.journal.digest(), "final claim's journal mismatch");
        output.journal = full;
    }
    Ok(Receipt::new(InnerReceipt::Succinct(final_receipt), journal.bytes))
}

struct State {
    started: Vec<bool>,
    products: Vec<Option<Product>>,
    finished: Vec<bool>,
    gpu_running: usize,
    /// GPU jobs running that aren't light.
    heavy_running: usize,
    exclusive_running: bool,
    error: Option<anyhow::Error>,
}

/// Runs every node on `lanes` threads; returns the product of `last`.
fn run(work: &Work, lanes: usize, last: usize) -> anyhow::Result<Product> {
    let n = work.nodes.len();
    // Longest estimated chain from each node to the end (nodes are added in dependency order).
    let mut height = vec![0.0f64; n];
    for i in (0..n).rev() {
        height[i] += work.nodes[i].cost;
        for &d in &work.nodes[i].deps {
            height[d] = height[d].max(height[i]);
        }
    }
    let state = Mutex::new(State {
        started: vec![false; n],
        products: (0..n).map(|_| None).collect(),
        finished: vec![false; n],
        gpu_running: 0,
        heavy_running: 0,
        exclusive_running: false,
        error: None,
    });
    let wake = Condvar::new();
    let origin = Instant::now();
    let timeline = std::env::var("R0_TL").is_ok_and(|v| v == "1");
    std::thread::scope(|scope| {
        for lane in 0..lanes {
            let (state, wake, height) = (&state, &wake, &height);
            scope.spawn(move || {
                let prover = match get_prover_server(&ProverOpts::succinct()) {
                    Ok(prover) => prover,
                    Err(e) => {
                        state.lock().unwrap().error.get_or_insert(e);
                        return wake.notify_all();
                    }
                };
                let ctx = VerifierContext::default();
                loop {
                    let mut s = state.lock().unwrap();
                    let (index, inputs) = loop {
                        if s.error.is_some() || s.finished.iter().all(|f| *f) {
                            return wake.notify_all();
                        }
                        let ready = (0..n)
                            .filter(|&i| !s.started[i] && work.nodes[i].deps.iter().all(|&d| s.finished[d]))
                            .filter(|&i| {
                                let node = &work.nodes[i];
                                node.cpu_only
                                    || (node.exclusive && s.heavy_running == 0 && s.gpu_running < lanes)
                                    || (node.light && s.gpu_running < lanes)
                                    || (!node.exclusive && !s.exclusive_running && s.gpu_running < lanes)
                            })
                            .max_by(|&a, &b| height[a].total_cmp(&height[b]));
                        match ready {
                            Some(i) => {
                                s.started[i] = true;
                                let node = &work.nodes[i];
                                if !node.cpu_only {
                                    s.gpu_running += 1;
                                    s.heavy_running += usize::from(!node.light);
                                    s.exclusive_running |= node.exclusive;
                                }
                                let inputs: Vec<Product> = node.deps.iter().map(|&d| s.products[d].take().unwrap()).collect();
                                break (i, inputs);
                            }
                            None => s = wake.wait(s).unwrap(),
                        }
                    };
                    drop(s);
                    let started = origin.elapsed().as_secs_f64();
                    let result = execute(work, prover.as_ref(), &ctx, index, inputs);
                    if timeline {
                        eprintln!("[sched {started:8.3} {:7.3}] lane {lane}: {}", origin.elapsed().as_secs_f64() - started,
                            describe(work, index));
                    }
                    let mut s = state.lock().unwrap();
                    let node = &work.nodes[index];
                    if !node.cpu_only {
                        s.gpu_running -= 1;
                        s.heavy_running -= usize::from(!node.light);
                        s.exclusive_running &= !node.exclusive;
                    }
                    match result {
                        Ok(product) => {
                            s.products[index] = Some(product);
                            s.finished[index] = true;
                        }
                        Err(e) => {
                            s.error.get_or_insert(e.context(describe(work, index)));
                        }
                    }
                    drop(s);
                    wake.notify_all();
                }
            });
        }
    });
    let mut s = state.into_inner().unwrap();
    if let Some(e) = s.error.take() {
        return Err(e);
    }
    Ok(s.products[last].take().unwrap())
}

fn describe(work: &Work, index: usize) -> String {
    match &work.nodes[index].job {
        Job::Preflight(s) => format!("preflight segment {s} (po2 {})", work.segments[*s].po2()),
        Job::Segment(s) => format!("prove segment {s} (po2 {})", work.segments[*s].po2()),
        Job::Keccak(r) => format!("keccak {r} (po2 {})", work.requests[*r].po2),
        Job::Union => "union".into(),
        Job::Lift => "lift".into(),
        Job::Join => "join".into(),
        Job::Resolve => "resolve".into(),
    }
}

fn execute(
    work: &Work,
    prover: &dyn risc0_zkvm::ProverServer,
    ctx: &VerifierContext,
    index: usize,
    mut inputs: Vec<Product>,
) -> anyhow::Result<Product> {
    let mut take = || inputs.remove(0);
    Ok(match &work.nodes[index].job {
        Job::Preflight(s) => Product::Preflight(prover.segment_preflight(&work.segments[*s])?),
        Job::Segment(s) => {
            let Product::Preflight(preflight) = take() else { unreachable!() };
            let mut receipt = prover.prove_segment_core(ctx, preflight)?;
            if let Some(output) = &work.outputs[*s] {
                // As risc0's prove_session: the last segment's claim carries the session output.
                let full = MaybePruned::Value(Some(output.clone()));
                ensure!(receipt.claim.output.digest() == full.digest(), "segment {s}: session output mismatch");
                receipt.claim.output = full;
            }
            Product::Segment(receipt)
        }
        Job::Keccak(r) => Product::Unknown(prover.prove_keccak(&work.requests[*r]).context("prove keccak")?),
        Job::Union => {
            let (Product::Unknown(a), Product::Unknown(b)) = (take(), take()) else { unreachable!() };
            Product::Unknown(prover.union(&a, &b)?.into_unknown())
        }
        Job::Lift => {
            let Product::Segment(receipt) = take() else { unreachable!() };
            Product::Claim(prover.lift(&receipt)?)
        }
        Job::Join => {
            let (Product::Claim(left), Product::Claim(right)) = (take(), take()) else { unreachable!() };
            Product::Claim(prover.join(&left, &right)?)
        }
        Job::Resolve => {
            let Product::Claim(conditional) = take() else { unreachable!() };
            let assumption = match take() {
                Product::Claim(receipt) => receipt.into_unknown(),
                Product::Unknown(receipt) => receipt,
                _ => unreachable!(),
            };
            Product::Claim(prover.resolve(&conditional, &assumption)?)
        }
    })
}
