//! `bos tx-report`: what a lending tx actually published (plan 4.3), and a byte scan for anything
//! that identifies an owner. The observed-privacy report (`docs/spikes/P4-privacy-observed.md`)
//! is built from its output.

use anyhow::{Context as _, Result, bail};
use bosphorus_client::{Client, Holder, lending::MarketId};
use clap::Args;
use common::{HashType, transaction::LeeTransaction};
use lee::AccountId;

#[derive(Args)]
pub struct TxReport {
    /// Tx hash (hex), as printed by `bos` ("tx … included in block …").
    #[arg(long)]
    tx: String,
    /// Scan for this owner's id and keys, and with `--market` its position salt.
    #[arg(long)]
    owner: Option<Holder>,
    #[arg(long, value_parser = bosphorus_client::lending::parse_market_id)]
    market: Option<MarketId>,
    /// A pool (E10): decode its effects; with `--label`, scan for the labels and their records.
    #[arg(long)]
    pool: Option<Holder>,
    /// Repeatable; needs `--pool`.
    #[arg(long, requires = "pool")]
    label: Vec<String>,
    #[arg(long, default_value_t = 0)]
    index: u32,
    /// Exit non-zero if anything identifying is found.
    #[arg(long)]
    check: bool,
}

/// A message to `program`: the pool's, lending's, or a token's (the native token's has the same
/// layout).
fn message(data: &[u8], program: AccountId, pool: Option<AccountId>) -> String {
    if Some(program) == pool
        && let Ok(m) = borsh::from_slice::<bosphorus_pool::Message>(data)
    {
        return format!("pool {m:?}");
    }
    let token = borsh::from_slice::<bosphorus_token::Message>(data).ok();
    if program == lee::native_token::NATIVE_TOKEN_PROGRAM_ID
        && let Some(m) = &token
    {
        return format!("native {m:?}");
    }
    // A short message can decode as both: name both.
    match (borsh::from_slice::<bosphorus_lending::Message>(data).ok(), token) {
        (Some(l), Some(t)) => format!("token {t:?} (or lending {l:?})"),
        (Some(l), None) => format!("lending {l:?}"),
        (None, Some(t)) => format!("token {t:?}"),
        (None, None) => format!("{} undecoded bytes", data.len()),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub async fn tx_report(client: &Client, cmd: TxReport) -> Result<()> {
    let hash: HashType = cmd.tx.parse().map_err(|e| anyhow::anyhow!("bad tx hash: {e}"))?;
    let (tx, block) = client.wallet.get_transaction(hash).await?.context("tx not found")?;
    let bytes = borsh::to_vec(&tx)?;
    let pool = cmd.pool.map(Holder::id);
    let context = match &tx {
        LeeTransaction::Public(tx) => {
            let m = tx.message();
            println!("tx {hash}: PUBLIC, block {block}, {} bytes", bytes.len());
            let root = &m.execution.root;
            println!("  root {} (under {}): {}", root.to.account_id, root.to.program_account_id, message(&root.message, root.to.program_account_id, pool));
            println!("  signers {}  fee {:?}", m.nonces.len(), m.fee.is_some());
            &m.public_context
        }
        LeeTransaction::PrivacyPreserving(tx) => {
            let m = tx.message();
            let message_len = borsh::to_vec(m)?.len();
            println!("tx {hash}: PRIVATE, block {block}, {} bytes ({message_len} message, {} proof and signatures)", bytes.len(), bytes.len() - message_len);
            let e = &m.execution;
            println!("  validity {:?} (the timestamp window's start is the claimed t, ≈ when proving began)", e.validity);
            match &e.public_root {
                Some(root) => println!("  public root {}: {}", root.to.account_id, message(&root.message, root.to.program_account_id, pool)),
                None => println!("  private root"),
            }
            println!("  boundary: {} steps", e.boundary.len());
            for step in &e.boundary {
                match step {
                    lee::BoundaryStep::PrivateToPublic(d) | lee::BoundaryStep::PublicToPrivate(d) => {
                        let dir = if matches!(step, lee::BoundaryStep::PrivateToPublic(_)) { "→ public" } else { "→ private" };
                        let to = d.envelope.to;
                        println!("    {dir} {} (under {}) from {}: {}", to.account_id, to.program_account_id, d.envelope.from.account_id, message(&d.envelope.message, to.program_account_id, pool));
                    }
                    other => println!("    {other:?}"),
                }
            }
            println!("  private actions: {}  async messages: {}", e.private_actions.len(), e.async_messages.len());
            println!("  signer nonces: {}", m.nonces.len());
            for c in &e.program_image_claims {
                println!("  program claim {c:?}");
            }
            &m.public_context
        }
    };
    println!("  public actors: {}", context.actors.len());
    for (actor, authority) in &context.actors {
        println!("    {} (under {}) {authority:?}", actor.account_id, actor.program_account_id);
    }

    let mut needles = vec![];
    for label in &cmd.label {
        let label = bosphorus_client::pool::parse_label(label)?;
        let pool = cmd.pool.expect("clap requires --pool").id();
        needles.push(("deposit label", label.to_vec()));
        needles.push(("deposit record", bosphorus_pool::record_id(&pool, &label).as_ref().to_vec()));
    }
    if let Some(holder) = cmd.owner {
        needles.push(("owner account id", holder.id().as_ref().to_vec()));
    }
    if let (Some(holder @ Holder::Private(_)), Some(market)) = (cmd.owner, cmd.market) {
        needles.push(("position salt", client.owner(holder, &market, cmd.index)?.salt.to_vec()));
    }
    if let Some(Holder::Private(id)) = cmd.owner {
        let keys = &client.wallet.storage().key_chain().private_account(id).context("not in this wallet")?.key_chain;
        needles.push(("nullifier public key", keys.nullifier_public_key.0.to_vec()));
        needles.push(("viewing public key (first 32 bytes)", keys.viewing_public_key.to_bytes()[..32].to_vec()));
    }
    if needles.is_empty() {
        return Ok(());
    }
    let found: Vec<_> = needles.iter().filter(|(_, n)| contains(&bytes, n)).map(|(what, _)| *what).collect();
    for (what, needle) in &needles {
        println!("  scan: {what}: {}", if contains(&bytes, needle) { "FOUND" } else { "absent" });
    }
    if found.is_empty() {
        println!("LEAKS none");
    } else {
        println!("LEAKS {}", found.join(", "));
        if cmd.check {
            bail!("identifying bytes in {hash}: {}", found.join(", "));
        }
    }
    Ok(())
}
