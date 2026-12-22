//! Why a check in [`super`] refused a transaction.
//!
//! [`VerifyError`] groups the refusals by the question the failed check asked.
//! An error that caused a refusal is its [`source`](std::error::Error::source),
//! never part of its message.

use crate::{
    error::{DecodeError, EncodeError},
    keypair::Pubkey,
    solana_sdk::instruction::InstructionError,
};

/// A transaction that fails a check.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The transaction does not have the shape the caller will authorize.
    #[error(transparent)]
    Envelope(#[from] EnvelopeError),
    /// The transaction invokes something the caller did not allow, or names a
    /// program or account it does not list.
    #[error(transparent)]
    Invocation(#[from] InvocationError),
    /// Something a check needs could not be read, so the check was not made.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// The action the transaction carries is not the one requested.
    #[error(transparent)]
    Action(#[from] ActionError),
    /// The token balances the transaction moves are not the ones requested.
    #[error(transparent)]
    Token(#[from] TokenError),
}

/// A transaction shaped, signed or priced as the caller does not allow,
/// whatever its instructions do.
#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    /// A builder returned a different number of transactions than the single
    /// one the action was expected to need.
    #[error("expected one transaction, got {found}")]
    TransactionCount { found: usize },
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
}

/// An instruction the caller did not allow, or cannot identify.
#[derive(Debug, thiserror::Error)]
pub enum InvocationError {
    /// A program outside the allowed set is invoked.
    #[error("transaction invokes {program}, which is not expected here")]
    UnexpectedProgram { program: Pubkey },
    /// An allowed program is invoked with an instruction that is not. `tag` is
    /// the instruction's leading byte (an Anchor program's first discriminator
    /// byte), absent when it carries no data, and is what names the offending
    /// call in a refusal an operator reads without the transaction in front of
    /// them.
    #[error("{program} is invoked with instruction {tag:?}, which is not expected here")]
    UnexpectedInstruction { program: Pubkey, tag: Option<u8> },
    /// A program or account index points past the static keys: it is loaded from
    /// a lookup table that was not read, or names no account at all.
    #[error("{what} is not listed in the transaction and cannot be verified")]
    NotListed { what: &'static str },
}

/// Something a check needs that could not be read. Unreadable is not absent,
/// so each of these is a refusal.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// A transaction the builder returned does not decode.
    #[error("a returned transaction could not be read")]
    Transaction(#[source] DecodeError),
    /// An instruction's data or account list is too short to read a field the
    /// check needs.
    #[error("{what} could not be read")]
    Field { what: &'static str },
    /// The action's arguments do not decode against the program's IDL, so a
    /// check against them cannot be made.
    #[error("{action} arguments could not be read")]
    Arguments { action: &'static str },
    /// A lookup table the transaction names does not give the accounts it
    /// loads.
    #[error("lookup table {table} could not be read")]
    LookupTable {
        table: Pubkey,
        source: LookupTableError,
    },
    /// The request the transaction is held to cannot be compared with it.
    #[error(transparent)]
    Request(#[from] RequestError),
}

/// Why a lookup table does not give the accounts a transaction loads from it.
#[derive(Debug, thiserror::Error)]
pub enum LookupTableError {
    #[error("the account does not exist")]
    Missing,
    #[error("the account is owned by {owner}, not the lookup table program")]
    WrongOwner { owner: Pubkey },
    #[error("the account does not hold a lookup table")]
    Undecodable(#[source] InstructionError),
    #[error("the table has no entry at position {position}")]
    NoEntry { position: u8 },
}

/// A field of the caller's own request that names nothing a transaction can be
/// compared with.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("the request's hotspot key could not be read")]
    HotspotKey(#[source] helium_crypto::Error),
    #[error("the request's location could not be read")]
    Location(#[source] EncodeError),
    /// The amount is in a token data credits are not minted from or counted in.
    #[error("the request's mint amount could not be read")]
    MintAmount,
}

/// The requested action is missing, repeated, or differs from the request.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// The transaction carries a different number of the requested action than
    /// the one it was asked for. Zero is the important case: an action that was
    /// never built otherwise reads the same as one built correctly.
    #[error("expected exactly one {action}, found {found}")]
    Count { action: &'static str, found: usize },
    /// An account the action names is not the one that was requested.
    #[error("{action} names {actual} as its {role}, not the requested {expected}")]
    Account {
        action: &'static str,
        role: &'static str,
        expected: Pubkey,
        actual: Pubkey,
    },
    /// A value in the action's arguments is not the one that was requested.
    #[error("{action} carries {actual} as its {field}, not the requested {expected}")]
    Value {
        action: &'static str,
        field: &'static str,
        expected: String,
        actual: String,
    },
    /// The action sets a field the caller did not ask it to.
    #[error("{action} sets {field}, which was not requested")]
    Unrequested {
        action: &'static str,
        field: &'static str,
    },
    /// A proposal carries an action at the top level that it should only wrap.
    #[error("a proposal carries a top-level {action} instead of wrapping it")]
    NotWrapped { action: &'static str },
}

/// A token transfer or burn that differs from the one requested.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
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
}
