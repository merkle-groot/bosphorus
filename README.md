<div align="center">

# 🌊 Bosphorus

**Borrow and lend on Logos without telling the world it's you.**

A lending market on the [Logos Execution Zone](https://github.com/logos-blockchain/logos-execution-zone):
Morpho Blue-style isolated markets with private owners, plus the two things institutions need before
they can use privacy: **screened deposits** (Privacy Pools) and **solvency proofs**.

![LEZ](https://img.shields.io/badge/LEZ-v0.4.1-1f4b8f?style=flat-square)
![risc0](https://img.shields.io/badge/risc0-3.1-0b1220?style=flat-square)
![Rust](https://img.shields.io/badge/rust-2024-b7410e?style=flat-square&logo=rust)
![GPU](https://img.shields.io/badge/proving-Metal%20%7C%20CUDA%20%7C%20CPU-e8963a?style=flat-square)
![Status](https://img.shields.io/badge/status-experimental-lightgrey?style=flat-square)
![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square)

[Website](https://bosphorus.primemodulus.com) · [Try it](#-try-it-in-basecamp) · [Compliance](#-private-and-compliant) · [TL;DR](#-tldr) · [App](#-the-app) · [Architecture](#-architecture) · [Actors](#-actors-and-claims) · [Privacy](#-privacy) · [Fees](#-network-fees-and-the-gas-voucher) · [Prover](#-the-gpu-prover) · [Privacy Pools](#-screened-pool-privacy-pools) · [Solvency proofs](#-solvency-proofs) · [Build](#-build) · [Limits](#-known-limits)

</div>

---

## 🚀 Try it in Basecamp

Bosphorus installs into [Logos Basecamp](https://github.com/logos-co/logos-basecamp) from its own
package repository, and runs against the LEZ testnet (v0.4.1). You need a Mac with Apple Silicon. For an overview first, see
[bosphorus.primemodulus.com](https://bosphorus.primemodulus.com).

1. Install **Basecamp 0.3.2** from its
   [release page](https://github.com/logos-co/logos-basecamp/releases/tag/0.3.2) (the
   `aarch64.dmg`).
2. In Basecamp, open **Settings** (the gear at the bottom of the sidebar), then **Package
   Repositories**. Under **Add a repository**, paste this URL and click **Add**:

   ```text
   https://raw.githubusercontent.com/merkle-groot/bosphorus/main/basecamp/catalog/logos-repo.json
   ```

3. Go to **Applications** and pick the **Finance** category (or search for it). Click
   **Bosphorus** (version **0.4.0**), then **Install**. Its core module comes with it.
   The packages aren't signed yet, so Basecamp says it can't confirm who published them.
4. Open Bosphorus and click **Create a wallet**. Write down the recovery words. While you do,
   your computer gets a gas voucher to pay its first network fees (see
   [below](#-network-fees-and-the-gas-voucher)), then proves a claim for some free test WBTC,
   which lands in your private account.
5. Follow the guide: put the WBTC up as collateral, borrow USDC against it, and lend what you
   don't need. Each private step is proved on your GPU, which takes a minute or so.

The testnet makes blocks unevenly. Most things land within a few minutes, but sometimes it pauses
for 10 minutes or more, and the app tells you when it does. Everything is test money: the faucet
gives each wallet USDC, WETH and WBTC once a day.

Installed 0.2.0 before? It was built for LEZ v0.3.1, and the testnet has since moved to v0.4.1 on
a fresh chain, so old wallets and positions are gone. Update to 0.4.0 and create a new wallet.

---

## 🏛 Private and compliant

Institutions want privacy from the market, not from their auditors. Bosphorus gives them both:

- 🛡 **Screened deposits, with Privacy Pools.** Money enters through a screened pool built on the
  [Privacy Pools](https://privacypools.com) design. A screener approves clean
  deposits, and you can later prove yours is one of them without saying which. Never approved?
  You can always take it back.
- 📜 **Solvency proofs.** Prove to an auditor that one of a market's positions is yours and is
  healthy, without revealing which one. Takes 6–10 seconds.

Both are early experiments. See [Known limits](#-known-limits).

---

## ⚡ TL;DR

- **What it is.** A money market (supply, borrow, repay, liquidate) on LEZ v0.4.1. Markets are
  isolated and immutable, in the style of Morpho Blue, with an Aave-style kinked interest-rate
  curve.
- **What's private.** Positions are public, so anyone can check health and liquidate. **Who owns
  them isn't.** A private account acts on its positions through private transactions, and nothing
  published links a position to its owner. Lenders can go further and hold their shares inside
  their own private account, with no public position at all.
- **How.** LEZ makes privacy an account type. A private op runs the lending program at the owner's
  own actor *inside the owner's zero-knowledge proof*, and the sequencer verifies it with LEZ's own
  circuit. I didn't write a shielded pool or a verifier.
- **⚡ The optimized prover.** risc0 3.1 has no Metal backend, so a private borrow took
  **~15 minutes** on an M1. I wrote GPU kernels for it and my own proving schedule: **920 s → ~45 s**
  for a real borrow on an 8 GB M1 Air.
- **Compliance without surveillance.** Screened deposits (Privacy Pools) and solvency proofs, [above](#-private-and-compliant).
- **Everything runs on your machine.** The app, the client, the maths, the prover and the wallet.
  There's no account with me. The one server is the gas voucher server, which hands a new wallet
  its first network fees. Ships as a [Basecamp](https://logos.co) module.

```text
 ABOVE THE SURFACE · anyone sees
┌──────────────────────────────────┐
│ USDC  120,000.00   [ Dive ↓    ] │
│ WBTC        2.00   [ Dive ↓    ] │
└──────────────────────────────────┘               WHAT THE CHAIN SEES
                 │ dive                           ┌────────────────────────────────┐
~~~~~~~~~~~~~~~~~│~~~~~~~~~~~~~~~~~~              │ position    7f3a…c91e          │
                 ▼                                │ collateral  0.50 WBTC          │
┌──────────────────────────────────┐              │ debt        75,000 USDC        │
│ WBTC        0.50   [ Surface ↑ ] │  ─ proof ─▶  │ health      1.42               │
│ USDC   75,000.00   [ Pay back  ] │              │ owner       ░░░░░░  hidden     │
└──────────────────────────────────┘              │ signer      none               │
 BELOW THE SURFACE · your laptop                  └────────────────────────────────┘
```

---

## 📱 The app

A [Basecamp](https://logos.co) module. Public balances sit above the surface and private ones below;
a position's health is a water level.

<p align="center"><img src="site/img/app-wallet.png" alt="Wallet: public accounts above the surface, private accounts below, with Dive and Surface buttons" width="100%"></p>
<p align="center"><sub><b>Wallet.</b> Dive moves tokens into your private account; Surface brings them back.</sub></p>

<table>
<tr>
<td width="50%"><img src="site/img/app-markets.png" alt="Markets: rates, utilisation, borrowing limit and a fresh WBTC price"></td>
<td width="50%"><img src="site/img/app-position.png" alt="Position: a private position close to its sell line, shown as red water"></td>
</tr>
<tr>
<td align="center"><sub><b>Markets.</b> What lenders earn, what borrowers pay, the sell line and a fresh price.</sub></td>
<td align="center"><sub><b>Position.</b> Health as a water level. This private position is close to its sell line.</sub></td>
</tr>
</table>

<p align="center"><img src="site/img/app-activity.png" alt="Activity: private borrows and collateral, each proved on the GPU in about a minute" width="100%"></p>
<p align="center"><sub><b>Activity.</b> Every op is a job that survives restarts, proved on this laptop's GPU in about a minute.</sub></p>

---

## 🧭 Architecture

```mermaid
flowchart LR
    subgraph local["💻 Your machine"]
        direction TB
        ui["Basecamp module<br/>QML UI + C++ core"]
        cli["bos (CLI)"]
        ffi["ffi<br/>C ABI"]
        app["app<br/>jobs that survive restarts"]
        client["client<br/>claims, scans, tx building"]
        core["core<br/>all the maths, no LEZ types"]
        prover["prover<br/>GPU proving schedule"]
        wallet[("LEZ wallet<br/>keys + private state")]
        ui --> ffi --> app --> client
        cli --> client
        client --> core
        client --> prover
        client --- wallet
    end

    subgraph lez["⛓ LEZ v0.4.1 sequencer"]
        direction TB
        lending["lending<br/>config, market, position<br/>and user actors"]
        oracle["oracle<br/>push price feeds"]
        token["token<br/>one instance per asset"]
        pool["pool<br/>screened deposits"]
        faucet["faucet<br/>test tokens"]
        lending -- "Check (price claim)" --> oracle
        lending -- "Transfer" --> token
        pool -- "Transfer" --> token
        faucet -- "Transfer / Mint" --> token
    end

    client == "public tx  or  private tx + proof" ==> lez
    voucher["🎟 gas voucher server"] -- "sealed voucher" --> app
    pusher["📈 price publisher (hourly)"] -- publish --> oracle
    keeper["🤖 bos-keeper"] -- "scan blocks, liquidate" --> lending
    asp["🛡 screener (ASP)"] -- "approve labels" --> pool
```

| Path | Crate | What it does |
|---|---|---|
| `core/` | `bosphorus-core` | All the lending maths: shares, interest, IRM, health, liquidation, claim intervals. Pure Rust, no LEZ types |
| `programs/lending/` | `bosphorus-lending` | Markets, positions, borrowing, liquidation, fees, asset allowlist |
| `programs/oracle/` | `bosphorus-oracle` | Push price feeds, U256 prices at Morpho's 1e36 scale |
| `programs/token/` | `bosphorus-token` | Fungible token with the native token's messages (`Transfer`, `Credit`, `ReadState`); one instance per asset |
| `programs/pool/` + `provenance/` | `bosphorus-pool` | The screened pool (Privacy Pools model); its maths lives in `provenance/` |
| `programs/faucet/` | `bosphorus-faucet` | Daily test-token drops, and native LEZ for gas |
| `programs/disclosure/` + `disclosure/` | | Off-chain solvency-proof guest and its pure maths |
| `programs/methods/` | `bosphorus-methods` | Builds the guests and holds the in-process tests |
| `prover/` | `bosphorus-prover` | risc0's default prover, swapped in through a hook, with my own GPU schedule |
| `client/` | | Builds, checks and sends txs over LEZ's `wallet` crate; block scanner; gas voucher client |
| `voucher/` | `bosphorus-voucher` | The gas voucher server's protocol, proof of work, stock and ledger |
| `cli/` | `bos` | Command line for tokens, oracle, lending admin, markets, pool, disclosure, vouchers (`bos voucher serve` runs the server) |
| `keeper/` | `bos-keeper` | Liquidation bot for trusted markets |
| `app/` | `bos-app` | JSON-lines API for front-ends, with jobs that survive restarts |
| `ffi/` | | The app over a C ABI (`ffi/bosphorus_ffi.h`) |
| `basecamp/` | | The Basecamp module: C++ core and QML UI |
| `spikes/` | | Platform experiments; `spikes/vendor/` holds the patched risc0 crates and LEZ's `wallet` crate |
| `scripts/` | | End-to-end script per phase, testnet deploy, price pusher, proving benchmark |

> **Why `core` has no LEZ types.** The lending guest builds from `core`, so its image id is a
> function of the maths. Keeping LEZ glue out paid off when LEZ v0.4 replaced its execution model
> with actors: the port rewrote every program's glue, and `core` didn't change. New programs get
> their own pure crate so they can't change lending's image id by accident.

---

## 📐 Actors and claims

LEZ v0.4.1 runs programs as actors, and every program here is shaped by that:

1. **A handler sees one actor's state.** An actor is an account seen by one program. A program
   handles one message at one actor, and sees only that actor's state.
2. **No reading other state.** A program can't read another actor's state, not even one of its
   own program's. It can only send it messages, and the receiver knows who sent them: an actor
   takes internal messages only from its own program.

So a borrow can't "look up the share price and check health". Instead, **every op carries claims**
about the state it can't see. The user's own lending actor turns the claims into deltas and sends
them on, and **each actor checks the claims that concern it** against its own state:

```mermaid
sequenceDiagram
    autonumber
    participant U as user's lending actor
    participant M as market actor
    participant F as price feed (oracle)
    participant X as position actor
    participant V as loan vault (token)
    Note over U: borrow 75,000 USDC<br/>claims: ratio ∈ [lo, hi], price ∈ [lo, hi], window [t, t+20m)
    U->>F: Check { price claim, max_age, window_end }
    U->>M: Market { t, Borrow { ratio claim, assets, shares } }
    U->>X: Position { Borrow { shares, health bound } }
    U->>V: Transfer(75,000), authorised by lending's vault seed
    Note over F: check the real price ∈ claim and fresh
    Note over M: from lending only; accrue to t, check the real ratio ∈ claim, liquidity
    Note over X: from lending only; check health using the claim's worst-case end
    Note over V: pay out, or the whole tx fails
```

The maths in `core` is written so that **any value inside a claimed interval leaves lenders no
worse off**. Conversions always round in the protocol's favour from the conservative end of each
claim, and that's property-tested.

<details>
<summary><b>Market maths at a glance</b></summary>

| Piece | Rule |
|---|---|
| Shares | Morpho Blue, with virtual offsets (1e6 shares, 1 asset) against first-depositor inflation |
| Interest | Linear-kink IRM (Aave-shaped), compounded per accrual, capped at 10,000% APR |
| Health | `collateral × price × LLTV ≥ debt`, with `price.lo` and `ratio.hi` |
| Liquidation incentive | Morpho's `min(1.15, 1 / (1 − 0.3·(1 − LLTV)))` |
| Bad debt | Seize-all liquidations socialise the remainder across suppliers |
| Fees | Up to 25% of interest, minted as supply shares to the fee recipient |
| Assets | On-chain allowlist; market assets must run allowlisted, immutable bytecode |

</details>

---

## 🔒 Privacy

### One private op, end to end

```mermaid
sequenceDiagram
    actor U as Owner (private account)
    participant C as bos / app (your laptop)
    participant G as GPU prover
    participant S as LEZ sequencer
    participant O as Anyone (keeper, observer)
    U->>C: borrow 75,000 USDC on position 0
    Note over C: derive salt + position address<br/>run the lending program in the zkVM
    C->>G: prove (~45 s on an M1 GPU)
    G-->>C: succinct receipt
    C->>S: private tx (~226 KB): proof, nullifiers, commitments,<br/>messages to market, position, feed, vault
    Note over S: verify with LEZ's privacy circuit<br/>re-run the public part: each actor checks its claims
    S-->>U: USDC lands in a new commitment only you can open
    O->>S: read blocks
    Note over O: sees: position debt, market totals, vault outflow<br/>doesn't see: owner, keys, salt, receiving account
```

The owner's id, keys and position salt are witnesses: they never leave the machine. The fee comes
out of a private account inside the proof (your gas voucher, or your own private LEZ), so no public
account signs or pays, and none is linked. Payouts to your private account go to a fresh blinded
address only that account can open. Every private tx carries 7 padded notes, so the number of real
private accounts doesn't show.

### Position addresses

A position's address comes from its owner through a salt only the owner can compute. Positions can
be recovered from the wallet mnemonic alone by walking `index = 0, 1, …`.

```mermaid
flowchart LR
    subgraph proof["🔐 Stays in the proof"]
        sk["secret spending key<br/>(from the mnemonic)"]
        owner["owner account id"]
        salt["salt = HMAC-SHA256(key, market ‖ owner ‖ index)"]
        seed["seed = SHA256(market ‖ owner ‖ salt)"]
    end
    subgraph chain["🌐 Published"]
        pda["position = PDA(lending, seed)"]
    end
    sk --> salt
    owner --> salt
    owner --> seed
    salt --> seed
    seed --> pda
```

### Who sees what

| Flow | Public sees | Hidden |
|---|---|---|
| Public op | everything, including the owner (signer) | nothing |
| Dive (shield) | source account, token, amount | which private account |
| Private supply, borrow, repay, withdraw | position contents and history, amounts, claims, `t` to the minute | owner, salt, payer, receiver |
| Two positions of one owner | two unrelated addresses | that they're linked |
| Held lender shares (`--held`) | market totals, vault delta | that a position exists at all |
| Liquidation of a private position | everything about the liquidation | owner |

### What still leaks

- **Amounts and timing.** A distinctive amount, or a dive followed quickly by a supply, can link
  steps. Use unrelated amounts and let time pass.
- **Position contents.** Collateral, debt and liquidation price are public by design, so that
  anyone can liquidate. Hiding them is the next design (escrowed private positions).
- **The RPC operator** sees which accounts your client looks up and from where. On testnet that's
  the sequencer.
- **A small anonymity set** while few people use private mode.
- **The gas voucher server** learns your IP address and which voucher it gave you. It minted the
  voucher, so it can also see when the voucher pays a fee: the timing of your private txs, not
  what they do.

---

## ⛽ Network fees and the gas voucher

On LEZ v0.4 every transaction pays a fee in native LEZ, private ones too. A private op costs about
5.8M at the testnet's floor base fees, most of it for the ~226 KB proof, against under 1M for a
public supply. Fees rise when blocks fill up.

A new wallet holds no LEZ, so it couldn't pay for its first private step. Bosphorus gives it a
**gas voucher**: a private account holding 40M LEZ, minted in advance and shared with the wallet,
which the app then uses as the fee payer for private ops. That covers the guided steps (claim WBTC,
add it as collateral, borrow, claim USDC, lend it) at floor fees.

- The app asks the voucher server (`bos voucher serve`) for one while you write down your
  recovery words. It solves a small proof of work bound to the wallet's key, and the server answers
  with the voucher's keys sealed to that wallet, so only it can open them.
- The server never touches the chain and holds no payer key. It hands out each voucher once, at
  most 2 per address a day. The stock is small and I top it up by hand.
- The voucher pays while it holds a private op's current fee with 15% to spare. After that, fees
  come from your own private account; the app refuses a private op nothing can pay for before it
  proves anything.

---

## 🚀 The GPU prover

A private tx is only usable if proving it is. Out of the box, LEZ v0.4.1 proves with risc0 3.1,
which **has no Metal (Apple GPU) provers**. Its Metal flags compile kernels and then prove on the
CPU. On an 8 GB M1 Air, one private borrow takes **920 s**.

I fixed that in two layers. Neither one touches the LEZ circuit or the receipt format, and LEZ's
own proving code runs unchanged.

### 1. GPU kernels (`spikes/vendor/`)

Vendored risc0 crates (risc0-zkp 3.0.6, the 4.1 circuits) with Metal kernels for the whole segment
prover, each one **bit-exact with risc0's CPU code**:

- fused NTT and Merkle/FRI on the GPU;
- regenerated constraint kernels (flat sums, 400-op kernels, shared values stored);
- a register-resident Poseidon2 sponge and a 3-multiply Montgomery product for `Fp`;
- the rv32im accumulate step ported from risc0's CUDA;
- a NEON evaluator for the CPU's share of the constraint domain;
- all-zero groups committed without NTTs, and per-program recursion control groups cached;
- po2-19 segments, which cut peak memory from 9.8 to 5.2 GB so the prover fits in 8 GB.

### 2. My own schedule (`prover/`)

LEZ proves each guest the moment it runs, then the circuit's segments, its keccak proof and the
recursion proofs one after another, so the GPU sits idle through every CPU-only phase.
`bosphorus-prover` installs itself as risc0's default prover (through a small hook in a vendored
`risc0-zkvm`). It only executes the guests LEZ asks it to prove, and when LEZ proves the privacy
circuit, it **proves the whole dependency graph on two GPU lanes**:

```mermaid
flowchart TB
    subgraph lez["LEZ's schedule: one step at a time, the GPU waits in between"]
        direction LR
        a1["run + prove<br/>lending"] --> a2["run + prove<br/>token"] --> a3["run the<br/>circuit"] --> a4["prove its<br/>segments"] --> a5["keccak"] --> a6["13 recursion<br/>proofs"]
    end
    subgraph ours["bosphorus-prover: execute first, then a graph on two GPU lanes"]
        direction LR
        e["execute every guest<br/>and the circuit<br/>(CPU)"] --> g{{"dependency graph<br/>longest chain first"}}
        g --> l1["GPU lane 1<br/>po2-19 segments"]
        g --> l2["GPU lane 2<br/>small segments, keccak,<br/>recursion"]
        l1 --> r["succinct receipt"]
        l2 --> r
    end
    lez ~~~ ours
```

It also proves keccak at po2 14 instead of 17 (65 permutations per private account fit in 81
rows, not 131,072), and warms the GPU pipelines up when the app opens, so the first proof doesn't
pay ~60 s of kernel compilation.

### Results (8 GB M1 Air, real proofs, risc0 3.1)

| | Time | |
|---|---:|---|
| Private borrow, stock risc0 3.1 (CPU) | 920 s | `████████████████████████████████████████` |
| Private borrow, GPU kernels, one lane | 48.6 s | `██` |
| **Private borrow, GPU kernels + `bosphorus-prover`** | **44.7–46.2 s** | `██` |

- **The same transaction.** The GPU build produces the same 226,010-byte tx as the stock path, and
  the sequencer accepts it. On risc0 3.0.5 a stock verifier (crates.io, none of my patches,
  `spikes/stockverify`) accepted these proofs and rejected them with one journal bit flipped.
- **End to end in the app**, with syncing and sending, a private op takes about a minute; one the
  gas voucher pays for has a second private account in its proof and takes ~70 s.
- **The floor on this machine** is ~29 s: constraint evaluation and Poseidon2 alone needed that at
  the M1 GPU's peak multiply rate (measured on risc0 3.0).
- **CUDA** (NVIDIA) builds use risc0's stock CUDA backend, behind an opt-in feature. Without a GPU,
  proving falls back to the CPU.

```sh
./scripts/bench-proving.sh              # GPU if available, else CPU
BENCH_CPU=1 ./scripts/bench-proving.sh  # CPU only: the number to compare across machines
```

---

## 🛡 Screened pool (Privacy Pools)

*"What if it's dirty money?"* The pool brings the Privacy Pools model to LEZ as one ordinary program,
with LEZ's private accounts doing the hiding.

```mermaid
sequenceDiagram
    actor D as Depositor (public)
    participant P as pool program
    participant A as Screener (ASP)
    actor H as Holder (private)
    D->>P: Deposit 50,000 → label + public record, lot on H's private account
    A->>P: Approve(label) → new Merkle root of approved labels
    H->>P: Withdraw (private, ~50 s proof): "my label is under an accepted root"
    Note over P: pays out with nothing about the holder or the label
    alt never approved
        D->>P: Ragequit: take the deposit back (public, signed by both)
    end
```

- The screener **can approve, but can't move anyone's money**. If you're never approved, you can
  always take your deposit back, and nobody else can.
- A withdrawal touches three public accounts and names neither the holder nor the label.
- The approved set is an incremental Merkle tree (depth 11) so the screener's gas stays flat as it
  grows.

## 📜 Solvency proofs

*"Are you good for it?"* An auditor asks for something like **"one of this market's positions is
yours, with health ≥ 1.5 and collateral ≥ 1.5 WBTC"**. You prove it against every position in the
market at once, off chain:

```mermaid
flowchart LR
    aud["🧾 auditor<br/>builds the request<br/>from chain state"] -- "claims + every position<br/>(Merkle cover set)" --> own["💻 owner<br/>proves locally, 6–10 s"]
    own -- "receipt: request hash + pseudonym" --> ver["✅ auditor verifies<br/>learns: yes + disclosure id"]
```

The guest re-derives the owner's salt and position address from the spending key, checks the
claims with `core`'s health maths, and walks the Merkle path. The auditor learns that the claim
holds and a stable pseudonym, not which position it is. Nothing is deployed for this, and
lending's image id doesn't change.

---

## 🛠 Build

Needs the Rust toolchain in `rust-toolchain.toml` and the risc0 toolchain (`rzup`) for the guests.
Guests are built locally with `risc0_build::embed_methods`, not Docker, so image ids differ from
Docker builds.

```sh
# Rust: rust-toolchain.toml installs 1.98.1 on the first build
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# risc0 toolchain (open a new terminal after the install script so rzup is on PATH)
curl -L https://risczero.com/install | bash
rzup install cargo-risczero 3.1.0
rzup install r0vm 3.1.0
rzup install rust 1.97.0
```

```sh
cargo build --release -p bosphorus-cli -p bosphorus-keeper -p bosphorus-app
cargo test -p bosphorus-core
RISC0_DEV_MODE=1 cargo test -p bosphorus-methods   # not --release: LEZ's test utilities refuse it
```

Proving on the GPU is behind the `prove` feature (`cargo build --release -p bosphorus-cli --features
prove`; the FFI has it on by default). Real proofs need `RISC0_DEV_MODE` unset.

<details>
<summary><b>GPU setup (Metal or CUDA)</b></summary>

For Metal, install Xcode from the App Store, then:

```sh
sudo xcode-select -s /Applications/Xcode.app
xcodebuild -downloadComponent MetalToolchain
xcrun -sdk macosx metal --version   # should print "Apple metal version ..."
```

For CUDA, install the CUDA toolkit so that `nvcc` and `nvidia-smi` are on `PATH`. Close the
browser and other heavy apps before benchmarking; they skew the timings.

</details>

## ▶️ Run locally

You need a LEZ checkout at tag `v0.4.1` for the sequencer and the wallet:

```sh
git clone https://github.com/logos-blockchain/logos-execution-zone ~/Work/lez-v0.4.1
cd ~/Work/lez-v0.4.1 && git checkout v0.4.1
cargo build --release --features standalone -p sequencer_service
cargo build --release -p wallet
```

Start a dev-mode sequencer from this repo (state goes in `.localnet/`, delete it to reset):

```sh
mkdir -p .localnet
RISC0_DEV_MODE=1 ~/Work/lez-v0.4.1/target/release/sequencer_service \
  scripts/localnet/sequencer_config.json > .localnet/sequencer.log 2>&1 &
```

Then run the end-to-end scripts. They expect the wallet binary at
`~/Work/lez-v0.4.1/target/release/wallet`; set `WALLET=` to point elsewhere.

| Script | Covers |
|---|---|
| `scripts/phase2-e2e.sh` | tokens, oracle, a market, the public lending lifecycle |
| `scripts/phase3-e2e.sh` | liquidations by the keeper, fee claims |
| `scripts/phase4-e2e.sh` | private positions, recovery by index, tx privacy reports |
| `scripts/e9-held.sh` | lender shares held on a private account |
| `scripts/e10-pool.sh` | the screened pool (Privacy Pools): deposit, approve, withdraw, ragequit |
| `scripts/screened-e2e.sh` | a screened market: lenders and borrowers come in through the pool |
| `scripts/e11-disclosure.sh` | solvency proofs: request, prove, verify |
| `scripts/app-e2e.sh` | the `bos-app` API, including restarts mid-job |
| `scripts/ffi-smoke.sh` | the C ABI |

`NETWORK=testnet` points the deploy scripts (`phase5-deploy.sh`, `onboard-deploy.sh`) at
`https://testnet.lez.logos.co` with real proofs. Deployed ids are in
[DEPLOYMENTS.md](DEPLOYMENTS.md).

## ⌨️ Using `bos`

```sh
bos check --lending <id>                     # privacy circuit and deployed programs match this build
bos market list --lending <id>
bos status --lending <id> --market <hex>
bos market supply --lending <id> --market <hex> --from Public/... --assets 1000000
bos market borrow --lending <id> --market <hex> --owner Private/... --index 0 --assets 500000
bos pool deposit ...                         # a screened dive; `bos pool --help`
bos disclose prove ...                       # a solvency proof; `bos disclose --help`
bos tx-report --tx <hash> --owner Private/... --market <hex> --check  # what a tx published, scanned for the owner's bytes
bos voucher --help                           # gas vouchers: mint, serve, redeem
```

Any op with a `Private/` owner, sender or payer goes out as a private transaction. `bos --help`
lists the rest.

---

## ⚠️ Known limits

Bosphorus is experimental and **not audited**. I review it myself and track every finding;
these are the ones that matter most today:

- **Position contents are public** (collateral, debt, liquidation price). Only the owner is hidden,
  so this doesn't stop someone hunting a large position's liquidation price.
- **Liquidations claim the position's exact contents**, so a position that changes between the
  keeper's read and inclusion makes the liquidation fail and retry. Moving to lower-bound claims
  is planned.
- **Market trust is the client's job**, as on Morpho: markets are permissionless, so the app and
  keeper must only act on vetted markets and feeds. Tightening both is in progress.
- **The oracle is a single push publisher** with no deviation bounds.
- **Private borrowers rescue slowly**: a top-up or repay takes about a minute to prove, so borrow
  with a wide margin.
- **Fees after the voucher.** At floor fees the gas voucher covers the guided steps and about one
  more private op; when blocks are full, fees rise and it covers fewer. After that a wallet pays
  from its own private LEZ. The voucher stock is small and topped up by hand.
- **Solvency proofs' anonymity depends on the cover set**, which a hostile auditor can shrink.
- **Screening stops at the pool.** Lending markets accept any funds today; screened-only markets
  aren't designed yet.
- **Risk features:** the IRM is Aave-shaped, but Aave v3's borrow-LTV split, supply and borrow caps
  and close factor aren't built yet.
- **Targets LEZ v0.4.1 only**, and programs are immutable: a new build means a new deployment.
  `bos`, the keeper and the app refuse programs that aren't their own build. To prove against a
  deployment you need its exact ELFs (`bos programs --write-dir`).

## License

MIT OR Apache-2.0.
