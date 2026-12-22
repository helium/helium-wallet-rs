//! Checks a caller applies to a transaction built somewhere else.
//!
//! A transaction arriving from a remote builder is bytes the caller is about to
//! authorize, so what it may contain is the caller's policy, not the builder's.
//! These are the checks that policy is expressed with: each one is a single
//! question about a decoded transaction, and callers compose them with whatever
//! else they know about the action they asked for.
//!
//! A check that reads an account refuses one loaded from a lookup table, which
//! the transaction names only by position. Pass a builder's transactions
//! through [`verify::with_loaded_accounts`](crate::verify::with_loaded_accounts)
//! first for those accounts to be checked like any other.
//!
//! Available without the `txn` feature, since a caller that no longer builds
//! transactions still has to inspect them.

mod action;
mod lookup_table;
pub mod swap_route;
pub use action::*;
pub use lookup_table::with_loaded_accounts;

use std::collections::HashMap;

use crate::{
    keypair::Pubkey, programs::KnownProgram, solana_sdk::instruction::CompiledInstruction,
    transaction::VersionedTransaction,
};

/// Compute-unit limit a transaction cannot exceed, set by the runtime.
pub const MAX_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;

/// Compute units the runtime assumes per instruction when no limit is set.
const DEFAULT_COMPUTE_UNITS_PER_IX: u64 = 200_000;

/// A transaction that fails a check.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// A program or account index points past the static keys: it is loaded from
    /// a lookup table that was not read, or names no account at all.
    #[error("{what} is not listed in the transaction and cannot be verified")]
    LookupTable { what: &'static str },
    /// A lookup table the transaction names is missing, is not a lookup table,
    /// or is too short for a position the transaction loads from it.
    #[error("lookup table {table} could not be read")]
    LookupTableUnresolved { table: Pubkey },
    /// A program outside the allowed set is invoked.
    #[error("transaction invokes {program}, which is not expected here")]
    UnexpectedProgram { program: Pubkey },
    /// More than one signature is required, or none.
    #[error("transaction requires {required} signatures, expected exactly one")]
    SignerCount { required: u8 },
    /// The sole required signer is not the expected wallet.
    #[error("transaction must be signed by {expected}, not {actual:?}")]
    WrongSigner {
        expected: Pubkey,
        actual: Option<Pubkey>,
    },
    /// The prioritization fee exceeds what the caller allows.
    #[error("transaction prices compute at up to {lamports} lamports, above the {cap} allowed")]
    PriorityFee { lamports: u64, cap: u64 },
    /// The transaction is anchored to a durable nonce, so it never expires.
    #[error("transaction is anchored to a durable nonce and would never expire")]
    NonceAnchored,
    /// An allowed program is invoked with an instruction that is not. `tag` is
    /// the instruction's leading byte (an Anchor program's first discriminator
    /// byte), absent when it carries no data, and is what names the offending
    /// call in a refusal an operator reads without the transaction in front of
    /// them.
    #[error("{program} is invoked with instruction {tag:?}, which is not expected here")]
    UnexpectedInstruction { program: Pubkey, tag: Option<u8> },
    /// The transaction carries a different number of the requested action than
    /// the one it was asked for. Zero is the important case: an action that was
    /// never built otherwise reads the same as one built correctly.
    #[error("expected exactly one {action}, found {found}")]
    ActionCount { action: &'static str, found: usize },
    /// An account the action names is not the one that was requested.
    #[error("{action} names {actual} as its {role}, not the requested {expected}")]
    ActionAccount {
        action: &'static str,
        role: &'static str,
        expected: Pubkey,
        actual: Pubkey,
    },
    /// A value in the action's arguments is not the one that was requested.
    #[error("{action} carries {actual} as its {field}, not the requested {expected}")]
    ActionValue {
        action: &'static str,
        field: &'static str,
        expected: String,
        actual: String,
    },
    /// The action sets a field the caller did not ask it to.
    #[error("{action} sets {field}, which was not requested")]
    ActionUnrequested {
        action: &'static str,
        field: &'static str,
    },
    /// The action's arguments do not decode against the program's IDL, so a
    /// check against them cannot be made. Unreadable is not absent.
    #[error("{action} arguments could not be read")]
    ActionUnreadable { action: &'static str },
    /// A field of the request the transaction is held to does not parse, so
    /// the action cannot be compared with it.
    #[error("the request's {field} could not be read")]
    RequestUnreadable { field: &'static str },
    /// A proposal carries an action at the top level that it should only wrap.
    #[error("a proposal carries a top-level {action} instead of wrapping it")]
    ActionNotWrapped { action: &'static str },
    /// A builder returned a different number of transactions than the single
    /// one the action was expected to need.
    #[error("expected one transaction, got {found}")]
    TransactionCount { found: usize },
    /// A transfer is authorized by a wallet other than the expected one.
    #[error("transfer is authorized by {actual}, not {expected}")]
    WrongAuthority { expected: Pubkey, actual: Pubkey },
    /// A transfer moves funds out of an account other than the expected one.
    #[error("transfer moves funds from {actual}, not {expected}")]
    WrongSource { expected: Pubkey, actual: Pubkey },
    /// The amounts or recipients do not match what was asked for.
    #[error("the transfers do not match what was requested")]
    TransfersDiffer,
    /// The transaction destroys a different amount than was asked for.
    #[error("the transaction burns {actual}, not the requested {expected}")]
    BurnDiffers { expected: u64, actual: u64 },
    /// An instruction's data or account list is too short to read a field the
    /// check needs.
    #[error("{what} could not be read")]
    Malformed { what: &'static str },
}

/// The program a compiled instruction invokes.
///
/// Fails when the index points past the static keys. Solana rejects such a
/// transaction anyway, so this cannot be reached on chain; it is here so a
/// caller walking instructions never silently skips one it could not read.
pub fn instruction_program(
    tx: &VersionedTransaction,
    ix: &CompiledInstruction,
) -> Result<Pubkey, VerifyError> {
    tx.message
        .static_account_keys()
        .get(ix.program_id_index as usize)
        .copied()
        .ok_or(VerifyError::LookupTable { what: "a program" })
}

/// An account an instruction names, by its position in that instruction.
///
/// Fails when the account resolves through a lookup table, for the same reason
/// as [`instruction_program`]: an unread account is not a checked one.
/// [`with_loaded_accounts`] reads such accounts. Fails as
/// [`VerifyError::Malformed`] when the instruction names no account at `slot`.
pub fn instruction_account(
    tx: &VersionedTransaction,
    ix: &CompiledInstruction,
    slot: usize,
) -> Result<Pubkey, VerifyError> {
    let index = *ix.accounts.get(slot).ok_or(VerifyError::Malformed {
        what: "an instruction's account",
    })? as usize;
    tx.message
        .static_account_keys()
        .get(index)
        .copied()
        .ok_or(VerifyError::LookupTable { what: "an account" })
}

/// Compute Budget `SetComputeUnitLimit` and `SetComputeUnitPrice` tags.
pub(crate) const COMPUTE_UNIT_LIMIT_TAG: u8 = 2;
pub(crate) const COMPUTE_UNIT_PRICE_TAG: u8 = 3;

/// What a message's Compute Budget instructions set.
///
/// The runtime reads only the leading bytes of a limit or price and fails a
/// transaction that repeats either. A repeat is therefore not something a
/// landed transaction can carry; it is read here as the highest value, so
/// that what is priced is never less than what any one of them asks for. A
/// limit or price whose data is too short to read is not counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ComputeBudgetSettings {
    /// The highest limit set; `None` when none is.
    pub limit: Option<u32>,
    /// How many limits are set.
    pub limit_count: usize,
    /// The highest price set, in micro-lamports; zero when none is.
    pub price: u64,
}

/// Read the Compute Budget instructions among `instructions`, whose program
/// indices resolve through `keys`. An instruction whose program index lies
/// outside `keys` is not a Compute Budget one.
pub(crate) fn compute_budget_settings(
    keys: &[Pubkey],
    instructions: &[CompiledInstruction],
) -> ComputeBudgetSettings {
    let compute_budget = KnownProgram::ComputeBudget.id();
    let mut settings = ComputeBudgetSettings::default();
    for ix in instructions {
        if keys.get(usize::from(ix.program_id_index)) != Some(&compute_budget) {
            continue;
        }
        match ix.data.split_first() {
            Some((&COMPUTE_UNIT_LIMIT_TAG, rest)) => {
                if let Some(limit) = rest.first_chunk::<4>() {
                    let limit = u32::from_le_bytes(*limit);
                    settings.limit = settings.limit.max(Some(limit));
                    settings.limit_count += 1;
                }
            }
            Some((&COMPUTE_UNIT_PRICE_TAG, rest)) => {
                if let Some(price) = rest.first_chunk::<8>() {
                    settings.price = settings.price.max(u64::from_le_bytes(*price));
                }
            }
            _ => {}
        }
    }
    settings
}

/// Worst-case prioritization fee in lamports.
///
/// Solana charges `limit x price / 1e6`, rounded up. An absent limit means the
/// runtime default, which the fee is still charged against, so it is priced
/// too.
fn max_prioritization_fee(tx: &VersionedTransaction) -> u64 {
    let settings =
        compute_budget_settings(tx.message.static_account_keys(), tx.message.instructions());
    let limit = settings.limit.map(u64::from).unwrap_or_else(|| {
        (tx.message.instructions().len() as u64 * DEFAULT_COMPUTE_UNITS_PER_IX)
            .min(u64::from(MAX_COMPUTE_UNIT_LIMIT))
    });
    limit.saturating_mul(settings.price).div_ceil(1_000_000)
}

/// The single transaction a builder returned, held to what any caller is
/// willing to authorize before its contents are looked at.
///
/// One transaction, because an action expected to need one that arrives as
/// several is not that action. Priced within `max_micro_lamports`, because the
/// compute-budget instructions carry no intent a reviewer can read. And
/// requiring only `sole_signer`'s signature when one is named -- `None` allows
/// a co-signature, which some actions legitimately carry.
///
/// This is the preamble to every per-action check; those say what the
/// transaction must *do*, this says what shape it has to arrive in. Give those
/// checks the [`with_loaded_accounts`] copy of the returned transaction, and
/// sign the returned transaction itself.
pub fn sole_signable(
    data: &crate::blockchain_api::types::TransactionData,
    sole_signer: Option<&Pubkey>,
    max_micro_lamports: u64,
) -> Result<VersionedTransaction, VerifyError> {
    let mut txns = data
        .decode_transactions()
        .map_err(|_| VerifyError::Malformed {
            what: "a returned transaction",
        })?;
    if txns.len() != 1 {
        return Err(VerifyError::TransactionCount { found: txns.len() });
    }
    let txn = txns.remove(0);
    assert_priority_fee_within(&txn, max_micro_lamports)?;
    if let Some(signer) = sole_signer {
        assert_sole_signer(&txn, signer)?;
    }
    Ok(txn)
}

/// Refuse a transaction whose compute-unit price exceeds `max_micro_lamports`.
///
/// The compute-budget program carries no intent a reviewer can read, so a
/// ceiling is the only useful control over what a transaction costs in SOL.
pub fn assert_priority_fee_within(
    tx: &VersionedTransaction,
    max_micro_lamports: u64,
) -> Result<u64, VerifyError> {
    let lamports = max_prioritization_fee(tx);
    let cap = max_micro_lamports
        .saturating_mul(u64::from(MAX_COMPUTE_UNIT_LIMIT))
        .div_ceil(1_000_000);
    if lamports > cap {
        return Err(VerifyError::PriorityFee { lamports, cap });
    }
    Ok(lamports)
}

/// Refuse unless `wallet` is the transaction's only required signer.
///
/// The sole required signer is account 0, so this also establishes that the
/// wallet pays the fee.
pub fn assert_sole_signer(tx: &VersionedTransaction, wallet: &Pubkey) -> Result<(), VerifyError> {
    let required = tx.message.header().num_required_signatures;
    if required != 1 {
        return Err(VerifyError::SignerCount { required });
    }
    match tx.message.static_account_keys().first() {
        Some(signer) if signer == wallet => Ok(()),
        actual => Err(VerifyError::WrongSigner {
            expected: *wallet,
            actual: actual.copied(),
        }),
    }
}

/// A top-level instruction [`find_methods`] matched, with the transaction it
/// came from so its accounts can be resolved.
#[derive(Debug)]
pub struct NamedInstruction<'a> {
    tx: &'a VersionedTransaction,
    instruction: &'a CompiledInstruction,
    program: KnownProgram,
    /// The Anchor method name, for naming the action in a refusal.
    pub method: &'static str,
}

impl NamedInstruction<'_> {
    /// The account this instruction passes in position `index`.
    pub fn account(&self, index: usize) -> Result<Pubkey, VerifyError> {
        instruction_account(self.tx, self.instruction, index)
    }

    /// This instruction's arguments, decoded against the program's IDL.
    ///
    /// `None` when the body does not decode, which a caller checking an
    /// argument has to refuse on: an unreadable argument is not an absent one.
    pub fn args(&self) -> Option<serde_json::Value> {
        let discriminator: [u8; 8] = self.instruction.data.get(..8)?.try_into().ok()?;
        self.program
            .decode_instruction_args(&discriminator, &self.instruction.data[8..])
    }
}

/// Every top-level instruction across `txs` that invokes `program` by one of
/// `methods`.
///
/// A caller checks the accounts of what this returns, so what it does not
/// return is as load-bearing as what it does: an instruction whose program has
/// no shipped IDL, or whose discriminator that IDL does not name, is not a
/// match. Pair it with an emptiness check, or an action that was never built
/// reads the same as one that was built correctly.
pub fn find_methods<'a>(
    txs: &'a [VersionedTransaction],
    program: KnownProgram,
    methods: &[&str],
) -> Result<Vec<NamedInstruction<'a>>, VerifyError> {
    let id = program.id();
    let mut found = Vec::new();
    for tx in txs {
        for instruction in tx.message.instructions() {
            if instruction_program(tx, instruction)? != id {
                continue;
            }
            let Some(bytes) = instruction.data.get(..8) else {
                continue;
            };
            let discriminator: [u8; 8] = bytes.try_into().expect("8 bytes");
            let Some(method) = program.method_name(&discriminator) else {
                continue;
            };
            if methods.contains(&method) {
                found.push(NamedInstruction {
                    tx,
                    instruction,
                    program,
                    method,
                });
            }
        }
    }
    Ok(found)
}

/// Jupiter aggregator v6, the program that executes a swap route.
pub use crate::programs::JUPITER_V6_ID as JUPITER_AGGREGATOR_V6;

/// SPL-token instruction tags that destroy a balance: `Burn` and `BurnChecked`.
/// Both lay out `[account, mint, authority]`, so only the trailing decimals byte
/// differs and the amount sits in the same place.
const SPL_BURN_TAGS: [u8; 2] = [8, 15];

/// Refuse unless the transaction burns exactly `amount` of `token` from
/// `wallet`'s associated account, and does nothing else that moves a balance.
///
/// A burn is not recoverable, so the amount and the account it comes out of are
/// the whole of what a signer is agreeing to.
pub fn assert_spl_burn(
    unsigned: &[VersionedTransaction],
    wallet: &Pubkey,
    token: crate::token::Token,
    amount: u64,
) -> Result<(), VerifyError> {
    let spl_token = KnownProgram::SplToken.id();
    let compute_budget = KnownProgram::ComputeBudget.id();
    let source = token.associated_token_address(wallet);
    let mut burned: u64 = 0;
    let mut seen = 0usize;

    for tx in unsigned {
        for ix in tx.message.instructions() {
            let program = instruction_program(tx, ix)?;
            if program == compute_budget {
                continue;
            }
            if program != spl_token {
                return Err(VerifyError::UnexpectedProgram { program });
            }
            let tag = ix.data.first().copied().unwrap_or(u8::MAX);
            if !SPL_BURN_TAGS.contains(&tag) {
                return Err(VerifyError::UnexpectedInstruction {
                    program,
                    tag: ix.data.first().copied(),
                });
            }
            let from = instruction_account(tx, ix, 0)?;
            if from != source {
                return Err(VerifyError::WrongSource {
                    expected: source,
                    actual: from,
                });
            }
            let authority = instruction_account(tx, ix, 2)?;
            if authority != *wallet {
                return Err(VerifyError::WrongAuthority {
                    expected: *wallet,
                    actual: authority,
                });
            }
            burned = burned.saturating_add(spl_transfer_amount(&ix.data)?);
            seen += 1;
        }
    }

    // `seen == 0` is its own case: a response carrying no burn at all would
    // otherwise pass whenever the requested amount happened to be zero.
    if seen == 0 || burned != amount {
        return Err(VerifyError::BurnDiffers {
            expected: amount,
            actual: burned,
        });
    }
    Ok(())
}

/// SPL-token instruction tags that move a balance: `Transfer` and
/// `TransferChecked`. Their account layouts differ, which is why the tag has to
/// be read before the accounts mean anything.
const SPL_TRANSFER_TAGS: [u8; 2] = [3, 12];

/// The raw amount an SPL transfer moves, from its instruction data.
fn spl_transfer_amount(data: &[u8]) -> Result<u64, VerifyError> {
    data.get(1..9)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or(VerifyError::Malformed {
            what: "an SPL-token transfer amount",
        })
}

/// Refuse a transaction unless it moves exactly `expected` of `token` out of
/// `wallet`, and does nothing else.
///
/// `expected` is (recipient, raw amount) pairs; a recipient listed twice is
/// summed, so the comparison is against totals rather than instruction order.
///
/// The accounts that pin the outcome are the wallet's own token account as the
/// source, the wallet as the authority, and each recipient's token account as
/// the destination. Requiring the source to be the wallet's `token` account
/// fixes the mint without reading a mint account.
pub fn assert_spl_transfers(
    unsigned: &[VersionedTransaction],
    wallet: &Pubkey,
    token: crate::token::Token,
    expected: &[(Pubkey, u64)],
) -> Result<(), VerifyError> {
    let spl_token = KnownProgram::SplToken.id();
    let compute_budget = KnownProgram::ComputeBudget.id();
    let associated_token = KnownProgram::SplAssociatedToken.id();
    let source_account = token.associated_token_address(wallet);

    let mut want: HashMap<Pubkey, u64> = HashMap::new();
    for (recipient, amount) in expected {
        *want
            .entry(token.associated_token_address(recipient))
            .or_default() += amount;
    }

    let mut got: HashMap<Pubkey, u64> = HashMap::new();
    for tx in unsigned {
        for ix in tx.message.instructions() {
            let program = instruction_program(tx, ix)?;
            if program == compute_budget {
                continue;
            }
            if program == associated_token {
                // Tag 1 is CreateIdempotent, the only reason a transfer creates
                // an account. Tag 0 funds a brand-new account from the signer at
                // rent cost, for any owner, which the amount totals do not see.
                match ix.data.first() {
                    Some(1) => continue,
                    tag => {
                        return Err(VerifyError::UnexpectedInstruction {
                            program,
                            tag: tag.copied(),
                        })
                    }
                }
            }
            if program != spl_token {
                return Err(VerifyError::UnexpectedProgram { program });
            }
            let tag = ix.data.first().copied().unwrap_or(u8::MAX);
            if !SPL_TRANSFER_TAGS.contains(&tag) {
                return Err(VerifyError::UnexpectedInstruction {
                    program,
                    tag: ix.data.first().copied(),
                });
            }
            // Transfer is [source, dest, authority]; TransferChecked inserts the
            // mint, giving [source, mint, dest, authority].
            let (source, dest, authority) = if tag == 12 {
                (
                    instruction_account(tx, ix, 0)?,
                    instruction_account(tx, ix, 2)?,
                    instruction_account(tx, ix, 3)?,
                )
            } else {
                (
                    instruction_account(tx, ix, 0)?,
                    instruction_account(tx, ix, 1)?,
                    instruction_account(tx, ix, 2)?,
                )
            };
            if authority != *wallet {
                return Err(VerifyError::WrongAuthority {
                    expected: *wallet,
                    actual: authority,
                });
            }
            if source != source_account {
                return Err(VerifyError::WrongSource {
                    expected: source_account,
                    actual: source,
                });
            }
            *got.entry(dest).or_default() += spl_transfer_amount(&ix.data)?;
        }
    }

    if got != want {
        return Err(VerifyError::TransfersDiffer);
    }
    Ok(())
}

/// Refuse a transaction anchored to a durable nonce.
///
/// A durable nonce must be advanced by the first instruction, and anchoring to
/// one removes the blockhash expiry, so the signature stays submittable
/// indefinitely.
pub fn assert_not_nonce_anchored(tx: &VersionedTransaction) -> Result<(), VerifyError> {
    let Some(ix) = tx.message.instructions().first() else {
        return Ok(());
    };
    let program = instruction_program(tx, ix)?;
    // System-program tags are little-endian u32; 4 is AdvanceNonceAccount.
    if program == KnownProgram::SystemProgram.id() && ix.data.starts_with(&[4, 0, 0, 0]) {
        return Err(VerifyError::NonceAnchored);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solana_sdk::message::{Message, MessageHeader, VersionedMessage};

    /// A transaction whose first account is `signer`, carrying `(program, data)`
    /// pairs as instructions.
    fn tx(signer: Pubkey, required: u8, ixs: &[(Pubkey, Vec<u8>)]) -> VersionedTransaction {
        let mut keys = vec![signer];
        let instructions = ixs
            .iter()
            .map(|(program, data)| {
                keys.push(*program);
                CompiledInstruction {
                    program_id_index: (keys.len() - 1) as u8,
                    accounts: vec![0],
                    data: data.clone(),
                }
            })
            .collect();
        VersionedTransaction {
            signatures: vec![Default::default(); required.max(1) as usize],
            message: VersionedMessage::Legacy(Message {
                header: MessageHeader {
                    num_required_signatures: required,
                    num_readonly_signed_accounts: 0,
                    num_readonly_unsigned_accounts: 0,
                },
                account_keys: keys,
                recent_blockhash: Default::default(),
                instructions,
            }),
        }
    }

    fn budget(limit: u32, price: u64) -> Vec<(Pubkey, Vec<u8>)> {
        let cb = KnownProgram::ComputeBudget.id();
        let mut l = vec![2u8];
        l.extend_from_slice(&limit.to_le_bytes());
        let mut p = vec![3u8];
        p.extend_from_slice(&price.to_le_bytes());
        vec![(cb, l), (cb, p)]
    }

    #[test]
    fn prioritization_fee_is_limit_times_price() {
        // 1.4M CU at 1000 micro-lamports/CU is 1400 lamports.
        assert_eq!(
            max_prioritization_fee(&tx(Pubkey::new_unique(), 1, &budget(1_400_000, 1_000))),
            1_400
        );
    }

    #[test]
    fn an_absent_price_costs_nothing() {
        let cb = KnownProgram::ComputeBudget.id();
        let mut l = vec![2u8];
        l.extend_from_slice(&1_400_000u32.to_le_bytes());
        assert_eq!(
            max_prioritization_fee(&tx(Pubkey::new_unique(), 1, &[(cb, l)])),
            0
        );
    }

    #[test]
    fn an_absent_limit_is_priced_at_the_runtime_default() {
        let cb = KnownProgram::ComputeBudget.id();
        let mut p = vec![3u8];
        p.extend_from_slice(&1_000_000u64.to_le_bytes());
        // One instruction defaults to 200k CU, at 1 lamport per CU.
        assert_eq!(
            max_prioritization_fee(&tx(Pubkey::new_unique(), 1, &[(cb, p)])),
            200_000
        );
    }

    #[test]
    fn a_repeated_price_is_read_as_the_highest_in_either_order() {
        let cb = KnownProgram::ComputeBudget.id();
        let price = |value: u64| {
            let mut data = vec![3u8];
            data.extend_from_slice(&value.to_le_bytes());
            (cb, data)
        };
        let mut limit = vec![2u8];
        limit.extend_from_slice(&1_000_000u32.to_le_bytes());
        for prices in [
            [price(3_000_000), price(1_000_000)],
            [price(1_000_000), price(3_000_000)],
        ] {
            let mut ixs = vec![(cb, limit.clone())];
            ixs.extend(prices);
            // 1,000,000 CU at 3 lamports per CU.
            assert_eq!(
                max_prioritization_fee(&tx(Pubkey::new_unique(), 1, &ixs)),
                3_000_000
            );
        }
    }

    #[test]
    fn a_repeated_limit_is_read_as_the_highest_in_either_order() {
        let cb = KnownProgram::ComputeBudget.id();
        let limit = |value: u32| {
            let mut data = vec![2u8];
            data.extend_from_slice(&value.to_le_bytes());
            (cb, data)
        };
        let mut price = vec![3u8];
        price.extend_from_slice(&1_000_000u64.to_le_bytes());
        for limits in [
            [limit(2_000_000), limit(1_000_000)],
            [limit(1_000_000), limit(2_000_000)],
        ] {
            let mut ixs = vec![(cb, price.clone())];
            ixs.extend(limits);
            // 2,000,000 CU at 1 lamport per CU.
            assert_eq!(
                max_prioritization_fee(&tx(Pubkey::new_unique(), 1, &ixs)),
                2_000_000
            );
        }
    }

    #[test]
    fn compute_budget_settings_count_limits_and_ignore_short_data() {
        let cb = KnownProgram::ComputeBudget.id();
        let keys = [Pubkey::new_unique(), cb];
        let ix = |data: &[u8]| CompiledInstruction::new_from_raw_parts(1, data.to_vec(), vec![]);
        // The highest limit is read whichever order the limits come in.
        for limits in [
            [[2u8, 1, 0, 0, 0], [2, 9, 0, 0, 0]],
            [[2, 9, 0, 0, 0], [2, 1, 0, 0, 0]],
        ] {
            let settings = compute_budget_settings(
                &keys,
                &[
                    ix(&limits[0]),
                    ix(&limits[1]),
                    ix(&[2, 1, 0, 0]),
                    ix(&[3, 5, 0, 0, 0, 0, 0, 0, 0]),
                    ix(&[3, 5, 0, 0, 0, 0, 0, 0]),
                ],
            );
            assert_eq!(
                settings,
                ComputeBudgetSettings {
                    limit: Some(9),
                    limit_count: 2,
                    price: 5
                }
            );
        }
        // An instruction of another program is not a Compute Budget one.
        let other = CompiledInstruction::new_from_raw_parts(0, vec![2, 1, 0, 0, 0], vec![]);
        assert_eq!(
            compute_budget_settings(&keys, &[other]),
            ComputeBudgetSettings::default()
        );
    }

    #[test]
    fn a_price_above_the_cap_is_refused() {
        // Sized to take roughly a whole SOL in priority fee.
        let t = tx(Pubkey::new_unique(), 1, &budget(1_400_000, 714_285_714));
        let err = assert_priority_fee_within(&t, 2_500_000).expect_err("must refuse");
        assert!(matches!(err, VerifyError::PriorityFee { .. }), "{err}");
    }

    #[test]
    fn a_price_at_the_cap_is_allowed() {
        let t = tx(Pubkey::new_unique(), 1, &budget(1_400_000, 2_500_000));
        // 1.4M CU at 2.5M micro-lamports/CU is 3,500,000 lamports, or 0.0035
        // SOL: the ceiling itself, which must be allowed rather than refused.
        assert_eq!(
            assert_priority_fee_within(&t, 2_500_000).expect("the cap itself must pass"),
            3_500_000
        );
    }

    #[test]
    fn sole_signer_accepts_only_that_wallet() {
        let wallet = Pubkey::new_unique();
        assert_sole_signer(&tx(wallet, 1, &[]), &wallet).expect("the wallet signs");
        let err = assert_sole_signer(&tx(wallet, 1, &[]), &Pubkey::new_unique())
            .expect_err("another wallet must be refused");
        assert!(matches!(err, VerifyError::WrongSigner { .. }), "{err}");
    }

    #[test]
    fn sole_signer_refuses_a_co_signed_transaction() {
        let wallet = Pubkey::new_unique();
        let err = assert_sole_signer(&tx(wallet, 2, &[]), &wallet)
            .expect_err("two required signers must be refused");
        assert!(
            matches!(err, VerifyError::SignerCount { required: 2 }),
            "{err}"
        );
    }

    /// `sha256("global:mint_data_credits_v0")[..8]`, the discriminator the
    /// data-credits IDL declares for that method.
    const MINT_DC: [u8; 8] = [78, 109, 169, 132, 144, 94, 221, 57];

    #[test]
    fn a_named_method_on_the_named_program_is_found() {
        let dc = KnownProgram::DataCredits.id();
        let t = tx(Pubkey::new_unique(), 1, &[(dc, MINT_DC.to_vec())]);
        let found = find_methods(
            std::slice::from_ref(&t),
            KnownProgram::DataCredits,
            &["mint_data_credits_v0"],
        )
        .expect("a readable transaction");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].method, "mint_data_credits_v0");
    }

    #[test]
    fn the_same_discriminator_on_a_different_program_is_not_a_match() {
        // Anchor discriminators are per-method, not per-program, so a matching
        // 8 bytes on another program must not answer for the one asked about.
        let other = KnownProgram::Fanout.id();
        let t = tx(Pubkey::new_unique(), 1, &[(other, MINT_DC.to_vec())]);
        let found = find_methods(
            std::slice::from_ref(&t),
            KnownProgram::DataCredits,
            &["mint_data_credits_v0"],
        )
        .expect("a readable transaction");
        assert!(
            found.is_empty(),
            "matched {} on the wrong program",
            found.len()
        );
    }

    #[test]
    fn a_method_outside_the_requested_set_is_not_a_match() {
        let dc = KnownProgram::DataCredits.id();
        let t = tx(Pubkey::new_unique(), 1, &[(dc, MINT_DC.to_vec())]);
        let found = find_methods(
            std::slice::from_ref(&t),
            KnownProgram::DataCredits,
            &["burn_without_tracking_v0"],
        )
        .expect("a readable transaction");
        assert!(found.is_empty());
    }

    #[test]
    fn an_instruction_too_short_to_carry_a_discriminator_is_not_a_match() {
        let dc = KnownProgram::DataCredits.id();
        let t = tx(Pubkey::new_unique(), 1, &[(dc, vec![78, 109, 169])]);
        let found = find_methods(
            std::slice::from_ref(&t),
            KnownProgram::DataCredits,
            &["mint_data_credits_v0"],
        )
        .expect("a readable transaction");
        assert!(found.is_empty());
    }

    #[test]
    fn a_program_loaded_from_a_lookup_table_is_refused_rather_than_skipped() {
        // Skipping it would let an instruction the caller cannot read pass as
        // an instruction that is not there.
        let dc = KnownProgram::DataCredits.id();
        let mut t = tx(Pubkey::new_unique(), 1, &[(dc, MINT_DC.to_vec())]);
        if let VersionedMessage::Legacy(msg) = &mut t.message {
            msg.instructions[0].program_id_index = 99;
        }
        let err = find_methods(
            std::slice::from_ref(&t),
            KnownProgram::DataCredits,
            &["mint_data_credits_v0"],
        )
        .expect_err("an unreadable program must be refused");
        assert!(matches!(err, VerifyError::LookupTable { .. }), "{err}");
    }

    /// An SPL `Burn` (tag 8) laid out `[account, mint, authority]`.
    fn burn_ix(source: Pubkey, authority: Pubkey, amount: u64) -> VersionedTransaction {
        let mut data = vec![8u8];
        data.extend_from_slice(&amount.to_le_bytes());
        let keys = vec![
            authority,
            KnownProgram::SplToken.id(),
            source,
            Pubkey::new_unique(),
        ];
        VersionedTransaction {
            signatures: vec![Default::default()],
            message: VersionedMessage::Legacy(Message {
                header: MessageHeader {
                    num_required_signatures: 1,
                    num_readonly_signed_accounts: 0,
                    num_readonly_unsigned_accounts: 0,
                },
                account_keys: keys,
                recent_blockhash: Default::default(),
                instructions: vec![CompiledInstruction {
                    program_id_index: 1,
                    // [source, mint, authority]
                    accounts: vec![2, 3, 0],
                    data,
                }],
            }),
        }
    }

    #[test]
    fn a_burn_of_the_requested_amount_is_accepted() {
        let wallet = Pubkey::new_unique();
        let source = crate::token::Token::Hnt.associated_token_address(&wallet);
        assert_spl_burn(
            std::slice::from_ref(&burn_ix(source, wallet, 500)),
            &wallet,
            crate::token::Token::Hnt,
            500,
        )
        .expect("the requested burn");
    }

    #[test]
    fn a_burn_of_a_different_amount_is_refused() {
        let wallet = Pubkey::new_unique();
        let source = crate::token::Token::Hnt.associated_token_address(&wallet);
        let err = assert_spl_burn(
            std::slice::from_ref(&burn_ix(source, wallet, 501)),
            &wallet,
            crate::token::Token::Hnt,
            500,
        )
        .expect_err("a substituted amount must be refused");
        assert!(
            matches!(
                err,
                VerifyError::BurnDiffers {
                    expected: 500,
                    actual: 501
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_burn_from_another_account_is_refused() {
        let wallet = Pubkey::new_unique();
        let err = assert_spl_burn(
            std::slice::from_ref(&burn_ix(Pubkey::new_unique(), wallet, 500)),
            &wallet,
            crate::token::Token::Hnt,
            500,
        )
        .expect_err("a burn from another account must be refused");
        assert!(matches!(err, VerifyError::WrongSource { .. }), "{err}");
    }

    #[test]
    fn a_response_carrying_no_burn_is_refused_even_for_zero() {
        // Zero is the case an emptiness check has to be separate for: without
        // it, a response carrying nothing would satisfy a burn of nothing.
        let wallet = Pubkey::new_unique();
        let err = assert_spl_burn(&[], &wallet, crate::token::Token::Hnt, 0)
            .expect_err("a response with no burn must be refused");
        assert!(matches!(err, VerifyError::BurnDiffers { .. }), "{err}");
    }

    #[test]
    fn a_transfer_bundled_with_a_burn_is_refused() {
        let wallet = Pubkey::new_unique();
        let source = crate::token::Token::Hnt.associated_token_address(&wallet);
        let mut t = burn_ix(source, wallet, 500);
        if let VersionedMessage::Legacy(msg) = &mut t.message {
            msg.instructions[0].data[0] = 3; // Transfer
        }
        let err = assert_spl_burn(
            std::slice::from_ref(&t),
            &wallet,
            crate::token::Token::Hnt,
            500,
        )
        .expect_err("a transfer must not pass as a burn");
        assert!(
            matches!(err, VerifyError::UnexpectedInstruction { tag: Some(3), .. }),
            "{err}"
        );
    }

    #[test]
    fn a_lookup_table_program_is_refused() {
        let mut t = tx(Pubkey::new_unique(), 1, &[(Pubkey::new_unique(), vec![0])]);
        if let VersionedMessage::Legacy(msg) = &mut t.message {
            msg.instructions[0].program_id_index = 99;
        }
        let ix = &t.message.instructions()[0];
        let err = instruction_program(&t, ix).expect_err("an unreadable program is refused");
        assert!(matches!(err, VerifyError::LookupTable { .. }), "{err}");
    }

    #[test]
    fn a_nonce_anchored_transaction_is_refused() {
        let system = KnownProgram::SystemProgram.id();
        // Tag 4 is AdvanceNonceAccount; tag 2 is an ordinary Transfer.
        let anchored = tx(Pubkey::new_unique(), 1, &[(system, vec![4, 0, 0, 0])]);
        assert!(matches!(
            assert_not_nonce_anchored(&anchored).expect_err("must refuse"),
            VerifyError::NonceAnchored
        ));
        let ordinary = tx(Pubkey::new_unique(), 1, &[(system, vec![2, 0, 0, 0])]);
        assert_not_nonce_anchored(&ordinary).expect("an ordinary transfer is fine");
    }
}
