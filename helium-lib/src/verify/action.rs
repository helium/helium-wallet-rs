//! What a built transaction has to do to be the action that was asked for.
//!
//! Each check here answers one question: does this transaction carry the action
//! a caller requested, once, naming the accounts and values the caller named,
//! and nothing else? The account positions come from the IDLs this crate ships,
//! so a caller does not have to know a program's layout to hold a transaction
//! to its own intent.
//!
//! These are for a caller that asked a remote builder for an action and is
//! about to authorize the result -- either by signing it, or by serving it to
//! someone else who will.

use super::{
    find_methods, instruction_program, ActionError, EnvelopeError, InvocationError,
    NamedInstruction, ReadError, RequestError, VerifyError,
};
use crate::{
    asset,
    blockchain_api::types::{LatLng, OnboardDataOnlyHotspotRequest, UpdateInfoRequest},
    dao::{Dao, SubDao},
    hotspot,
    keypair::Pubkey,
    programs::KnownProgram,
    reward::ClaimableToken,
    token::{Token, TokenAmount},
    transaction::VersionedTransaction,
};

/// Bubblegum's `transfer` and `burn` name the asset's current owner at account
/// index 1. `transfer` names the wallet it is handed to at index 3 and the
/// asset's merkle tree at index 4; `burn` names the tree at index 3.
const ASSET_TRANSFER: &[&str] = &["transfer"];
const ASSET_BURN: &[&str] = &["burn"];
const LEAF_OWNER_INDEX: usize = 1;
const NEW_LEAF_OWNER_INDEX: usize = 3;
const TRANSFER_TREE_INDEX: usize = 4;
const BURN_TREE_INDEX: usize = 3;

/// `mint_data_credits_v0` names the wallet credited at index 4 and the wallet
/// whose HNT pays for it at index 5, and carries the HNT or DC amount in its
/// arguments.
const DC_MINT: &[&str] = &["mint_data_credits_v0"];
const DC_RECIPIENT_INDEX: usize = 4;
const DC_MINT_OWNER_INDEX: usize = 5;

/// `delegate_data_credits_v0` names the sub-dao at index 4 and carries the
/// router key and amount in its arguments.
const DC_DELEGATE: &[&str] = &["delegate_data_credits_v0"];
const DC_SUB_DAO_INDEX: usize = 4;

/// `burn_without_tracking_v0` declares its accounts as one composite, which
/// Anchor flattens into the instruction; the owner is third.
const DC_BURN: &[&str] = &["burn_without_tracking_v0"];
const DC_BURN_OWNER_INDEX: usize = 2;

/// Both reward-destination updates put the recipient account the destination
/// is kept on at index 0, the owner-signer at index 1 and the new destination
/// at index 2.
const REWARDS_DESTINATION: &[&str] =
    &["update_destination_v0", "update_compression_destination_v0"];
const DESTINATION_RECIPIENT_INDEX: usize = 0;
const DESTINATION_OWNER_INDEX: usize = 1;
const DESTINATION_INDEX: usize = 2;

/// A hotspot with no recipient account yet gets one in the same transaction.
/// Both initializations name the recipient they create at index 2.
const REWARDS_RECIPIENT_INIT: &[&str] = &[
    "initialize_recipient_v0",
    "initialize_compression_recipient_v0",
];
const INIT_RECIPIENT_INDEX: usize = 2;

/// Both info updates and both data-only onboards name the hotspot's info
/// account at index 2 and its owner at index 3, and carry the asserted location
/// in their arguments. The program derives the info account from the hotspot's
/// entity key and network, so it is the account that names the hotspot.
const HOTSPOT_INFO_INDEX: usize = 2;
const HOTSPOT_OWNER_INDEX: usize = 3;

/// `issue_data_only_entity_v0` names the hotspot's key-to-asset account at
/// index 8, which the program derives from the entity key it mints, and the
/// wallet the hotspot is minted to at index 10.
const HOTSPOT_ISSUE: &[&str] = &["issue_data_only_entity_v0"];
const ISSUE_KEY_TO_ASSET_INDEX: usize = 8;
const ISSUE_RECIPIENT_INDEX: usize = 10;

fn onboard_method(subdao: SubDao) -> &'static str {
    match subdao {
        SubDao::Iot => "onboard_data_only_iot_hotspot_v0",
        SubDao::Mobile => "onboard_data_only_mobile_hotspot_v0",
    }
}

fn update_method(subdao: SubDao) -> &'static str {
    match subdao {
        SubDao::Iot => "update_iot_info_v0",
        SubDao::Mobile => "update_mobile_info_v0",
    }
}

/// One action, as the instructions a transaction built for it may hold.
///
/// Besides Compute Budget instructions, which carry no intent and whose price
/// [`super::assert_priority_fee_within`] caps, that is the action's own
/// instruction and the `setup` instructions of the same program its builder
/// puts beside it. Anything else -- a SOL or token transfer, a call into
/// another program, another method of the same one -- is something the caller
/// did not ask for, authorized by the same signature.
struct Action<'a> {
    name: &'static str,
    program: KnownProgram,
    methods: &'a [&'a str],
    setup: &'a [&'a str],
}

impl<'a> Action<'a> {
    /// An action with no setup instructions.
    fn new(name: &'static str, program: KnownProgram, methods: &'a [&'a str]) -> Self {
        Self {
            name,
            program,
            methods,
            setup: &[],
        }
    }

    /// Refuse any top-level instruction across `txs` that is not this action's.
    fn holds_only(&self, txs: &[VersionedTransaction]) -> Result<(), VerifyError> {
        let compute_budget = KnownProgram::ComputeBudget.id();
        let id = self.program.id();
        txs.iter()
            .flat_map(|tx| tx.message.instructions().iter().map(move |ix| (tx, ix)))
            .try_for_each(|(tx, ix)| {
                let program = instruction_program(tx, ix)?;
                if program == compute_budget {
                    return Ok(());
                }
                if program != id {
                    return Err(InvocationError::UnexpectedProgram { program }.into());
                }
                let allowed = ix
                    .data
                    .first_chunk::<8>()
                    .and_then(|discriminator| self.program.method_name(discriminator))
                    .is_some_and(|method| {
                        self.methods.contains(&method) || self.setup.contains(&method)
                    });
                if allowed {
                    Ok(())
                } else {
                    Err(InvocationError::UnexpectedInstruction {
                        program,
                        tag: ix.data.first().copied(),
                    }
                    .into())
                }
            })
    }

    /// The one instruction that is this action, in the one transaction a builder
    /// returns for it, which holds nothing else.
    ///
    /// A second transaction is refused even when it holds only Compute Budget
    /// instructions, which `holds_only` lets through.
    fn sole<'t>(
        &self,
        txs: &'t [VersionedTransaction],
    ) -> Result<NamedInstruction<'t>, VerifyError> {
        if txs.len() != 1 {
            return Err(EnvelopeError::TransactionCount { found: txs.len() }.into());
        }
        self.holds_only(txs)?;
        one(txs, self.program, self.methods, self.name)
    }
}

/// The one instruction across `txs` invoking `program` by one of `methods`.
///
/// Zero and many are both refused: an action that was never built must not read
/// the same as one built correctly, and a second copy alongside the first is a
/// second action the caller did not ask for.
fn one<'a>(
    txs: &'a [VersionedTransaction],
    program: KnownProgram,
    methods: &[&str],
    action: &'static str,
) -> Result<NamedInstruction<'a>, VerifyError> {
    let mut found = find_methods(txs, program, methods)?;
    if found.len() != 1 {
        return Err(ActionError::Count {
            action,
            found: found.len(),
        }
        .into());
    }
    Ok(found.remove(0))
}

/// Refuse unless the account `ix` names at `index` is `expected`.
fn account_is(
    ix: &NamedInstruction<'_>,
    index: usize,
    expected: &Pubkey,
    action: &'static str,
    role: &'static str,
) -> Result<(), VerifyError> {
    let actual = ix.account(index)?;
    if actual != *expected {
        return Err(ActionError::Account {
            action,
            role,
            expected: *expected,
            actual,
        }
        .into());
    }
    Ok(())
}

/// The decoded arguments of `ix`, under the single `args` parameter the HPL
/// IDLs declare.
fn args(ix: &NamedInstruction<'_>, action: &'static str) -> Result<serde_json::Value, VerifyError> {
    ix.args()
        .map(|args| args["args"].clone())
        .ok_or(ReadError::Arguments { action }.into())
}

/// The hotspot a request names, by its helium public key.
fn requested_hotspot(key: &str) -> Result<helium_crypto::PublicKey, VerifyError> {
    key.parse()
        .map_err(|err| ReadError::from(RequestError::HotspotKey(err)).into())
}

/// Refuse unless the Bubblegum instruction `ix` acts on `asset`.
///
/// A Bubblegum instruction names its asset by a leaf: Bubblegum derives the
/// asset's id from the merkle tree and the leaf nonce the instruction carries,
/// and verifies the proof against a leaf hashed with that id. An instruction
/// whose tree and nonce do not derive to `asset` therefore cannot act on it,
/// and one that does cannot act on anything else.
fn assert_leaf_asset(
    ix: &NamedInstruction<'_>,
    tree_index: usize,
    asset: &Pubkey,
    action: &'static str,
) -> Result<(), VerifyError> {
    let tree = ix.account(tree_index)?;
    let nonce = ix
        .args()
        .and_then(|args| args["nonce"].as_u64())
        .ok_or(ReadError::Arguments { action })?;
    let actual = asset::id_for_leaf(&tree, nonce);
    if actual != *asset {
        return Err(ActionError::Account {
            action,
            role: "asset",
            expected: *asset,
            actual,
        }
        .into());
    }
    Ok(())
}

/// Refuse unless the transaction hands `asset` to `recipient`, on `owner`'s
/// authority, and does nothing else.
pub fn assert_asset_transfer(
    txs: &[VersionedTransaction],
    asset: &Pubkey,
    owner: &Pubkey,
    recipient: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "asset transfer";
    let ix = Action::new(ACTION, KnownProgram::Bubblegum, ASSET_TRANSFER).sole(txs)?;
    account_is(&ix, NEW_LEAF_OWNER_INDEX, recipient, ACTION, "recipient")?;
    account_is(&ix, LEAF_OWNER_INDEX, owner, ACTION, "current owner")?;
    assert_leaf_asset(&ix, TRANSFER_TREE_INDEX, asset, ACTION)
}

/// Refuse unless the transaction burns `asset`, held by `owner`, and does
/// nothing else.
pub fn assert_asset_burn(
    txs: &[VersionedTransaction],
    asset: &Pubkey,
    owner: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "asset burn";
    let ix = Action::new(ACTION, KnownProgram::Bubblegum, ASSET_BURN).sole(txs)?;
    account_is(&ix, LEAF_OWNER_INDEX, owner, ACTION, "owner")?;
    assert_leaf_asset(&ix, BURN_TREE_INDEX, asset, ACTION)
}

/// Refuse unless the transaction mints `amount` to `recipient`, paid for by
/// `owner`'s HNT, and does nothing else.
///
/// `amount` is either the HNT to burn or the DC to receive, whichever the
/// request named, and the other amount must be unset. Any other token is
/// refused as an unreadable request.
///
/// DC is non-transferable once minted, so a substituted recipient is not
/// recoverable: the HNT burns either way and the credits land elsewhere for
/// good.
pub fn assert_dc_mint(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    recipient: &Pubkey,
    amount: &TokenAmount,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits mint";
    let (set, unset) = match amount.token {
        Token::Hnt => ("hnt_amount", "dc_amount"),
        Token::Dc => ("dc_amount", "hnt_amount"),
        _ => return Err(ReadError::from(RequestError::MintAmount).into()),
    };
    let ix = Action::new(ACTION, KnownProgram::DataCredits, DC_MINT).sole(txs)?;
    account_is(&ix, DC_RECIPIENT_INDEX, recipient, ACTION, "recipient")?;
    account_is(&ix, DC_MINT_OWNER_INDEX, owner, ACTION, "payer")?;
    let args = args(&ix, ACTION)?;
    assert_arg_amount(&args, set, amount.amount, ACTION)?;
    assert_arg_unset(&args, unset, ACTION)
}

/// Refuse unless the transaction delegates `amount` DC to `router_key` on
/// `sub_dao`, and does nothing else.
///
/// The router key is an argument rather than an account, so a substituted one
/// resolves to a different escrow: the DC leaves the wallet and becomes
/// spendable by someone else's router, and nothing here reverses it.
///
/// A memo is an SPL Memo instruction, which the builder adds when the request
/// carries one, and it is refused: a caller must not request a memo.
pub fn assert_dc_delegate(
    txs: &[VersionedTransaction],
    sub_dao: &Pubkey,
    router_key: &str,
    amount: u64,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits delegation";
    let ix = Action::new(ACTION, KnownProgram::DataCredits, DC_DELEGATE).sole(txs)?;
    account_is(&ix, DC_SUB_DAO_INDEX, sub_dao, ACTION, "sub-dao")?;
    let args = args(&ix, ACTION)?;
    let actual = args["router_key"]
        .as_str()
        .ok_or(ReadError::Arguments { action: ACTION })?;
    if actual != router_key {
        return Err(ActionError::Value {
            action: ACTION,
            field: "router key",
            expected: router_key.to_string(),
            actual: actual.to_string(),
        }
        .into());
    }
    assert_arg_amount(&args, "amount", amount, ACTION)
}

/// Refuse unless the transaction burns `amount` DC held by `owner`, and does
/// nothing else.
pub fn assert_dc_burn(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    amount: u64,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits burn";
    let ix = Action::new(ACTION, KnownProgram::DataCredits, DC_BURN).sole(txs)?;
    account_is(&ix, DC_BURN_OWNER_INDEX, owner, ACTION, "holder")?;
    assert_arg_amount(&args(&ix, ACTION)?, "amount", amount, ACTION)
}

/// Refuse unless the amount argument `field` is `expected`.
fn assert_arg_amount(
    args: &serde_json::Value,
    field: &'static str,
    expected: u64,
    action: &'static str,
) -> Result<(), VerifyError> {
    let actual = args[field]
        .as_u64()
        .ok_or(ReadError::Arguments { action })?;
    if actual != expected {
        return Err(ActionError::Value {
            action,
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        }
        .into());
    }
    Ok(())
}

/// Refuse if the optional argument `field` carries a value.
fn assert_arg_unset(
    args: &serde_json::Value,
    field: &'static str,
    action: &'static str,
) -> Result<(), VerifyError> {
    if args[field].is_null() {
        Ok(())
    } else {
        Err(ActionError::Unrequested { action, field }.into())
    }
}

/// Refuse unless the transaction points `asset`'s `token` rewards at
/// `destination`, on `owner`'s authority, and does nothing else but create the
/// recipient account that destination is kept on.
///
/// The request names one lazy distributor, and the builder emits one update per
/// lazy distributor, so a request naming several is refused.
///
/// A substituted destination is the highest-value thing a builder can return:
/// unlike a one-off transfer it is a standing redirect that keeps paying after
/// the compromise is found, and undoing it needs a second on-chain action.
pub fn assert_rewards_destination(
    txs: &[VersionedTransaction],
    token: ClaimableToken,
    asset: &Pubkey,
    owner: &Pubkey,
    destination: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "rewards-destination update";
    let ix = Action {
        setup: REWARDS_RECIPIENT_INIT,
        ..Action::new(ACTION, KnownProgram::LazyDistributor, REWARDS_DESTINATION)
    }
    .sole(txs)?;
    account_is(&ix, DESTINATION_INDEX, destination, ACTION, "destination")?;
    account_is(&ix, DESTINATION_OWNER_INDEX, owner, ACTION, "authority")?;
    let recipient = token.recipient_key(asset);
    account_is(
        &ix,
        DESTINATION_RECIPIENT_INDEX,
        &recipient,
        ACTION,
        "recipient",
    )?;
    // A recipient is created at the payer's expense, so one created for any
    // other asset is rent the caller did not ask to pay.
    find_methods(txs, KnownProgram::LazyDistributor, REWARDS_RECIPIENT_INIT)?
        .iter()
        .try_for_each(|init| {
            account_is(
                init,
                INIT_RECIPIENT_INDEX,
                &recipient,
                ACTION,
                "initialized recipient",
            )
        })
}

/// Refuse unless the transaction mints `hotspot` to `recipient`, and does
/// nothing else.
///
/// The recipient is the whole of what issuing decides, and the add-gateway
/// token it is minted from cannot be spent twice to correct it.
pub fn assert_hotspot_issue(
    txs: &[VersionedTransaction],
    hotspot: &helium_crypto::PublicKey,
    recipient: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "hotspot issue";
    let ix = Action::new(ACTION, KnownProgram::HeliumEntityManager, HOTSPOT_ISSUE).sole(txs)?;
    account_is(
        &ix,
        ISSUE_KEY_TO_ASSET_INDEX,
        &Dao::Hnt.entity_key_to_kta_key(hotspot),
        ACTION,
        "key-to-asset",
    )?;
    account_is(&ix, ISSUE_RECIPIENT_INDEX, recipient, ACTION, "recipient")
}

/// The one `method` instruction of the hotspot-info program, alone, held to
/// `hotspot`'s info account on `subdao` and to `owner`.
fn sole_info_instruction<'t>(
    txs: &'t [VersionedTransaction],
    action: &'static str,
    method: &str,
    subdao: SubDao,
    hotspot: &helium_crypto::PublicKey,
    owner: &Pubkey,
) -> Result<NamedInstruction<'t>, VerifyError> {
    let ix = Action::new(action, KnownProgram::HeliumEntityManager, &[method]).sole(txs)?;
    account_is(
        &ix,
        HOTSPOT_INFO_INDEX,
        &subdao.info_key(hotspot),
        action,
        "hotspot info",
    )?;
    account_is(&ix, HOTSPOT_OWNER_INDEX, owner, action, "owner")?;
    Ok(ix)
}

/// Refuse unless the transaction onboards the hotspot `request` names, to the
/// network it names, at the location it asserts, as `owner`'s, and does nothing
/// else.
///
/// `owner` is the caller's to supply rather than the request's wallet, so a
/// caller that read the owner from chain holds the transaction to that.
pub fn assert_hotspot_onboard(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    request: &OnboardDataOnlyHotspotRequest,
) -> Result<(), VerifyError> {
    const ACTION: &str = "hotspot onboard";
    let subdao = SubDao::from(request.network);
    let hotspot = requested_hotspot(&request.hotspot_address)?;
    let ix = sole_info_instruction(txs, ACTION, onboard_method(subdao), subdao, &hotspot, owner)?;
    assert_asserted_location(&args(&ix, ACTION)?, request.lat, request.lng, ACTION)
}

/// Refuse unless the transaction updates the hotspot `request` names, on the
/// network it names, as `owner`'s, to the location it asserts, sets nothing
/// else the request did not ask for, and does nothing else.
///
/// Location is compared exactly, from the coordinates the request carries. Gain
/// and elevation are checked only for presence: their unit conversion belongs
/// to whoever built the transaction, and a second copy of its rounding here
/// would refuse honest updates the day it changes. `owner` is the caller's to
/// supply, as for [`assert_hotspot_onboard`].
pub fn assert_hotspot_update(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    request: &UpdateInfoRequest,
) -> Result<(), VerifyError> {
    const ACTION: &str = "hotspot info update";
    let subdao = SubDao::from(request.device_type);
    let hotspot = requested_hotspot(&request.entity_pub_key)?;
    let ix = sole_info_instruction(txs, ACTION, update_method(subdao), subdao, &hotspot, owner)?;
    let args = args(&ix, ACTION)?;
    let (lat, lon) = request
        .location
        .map(|LatLng { lat, lng }| (Some(lat), Some(lng)))
        .unwrap_or_default();
    assert_asserted_location(&args, lat, lon, ACTION)?;
    [
        ("gain", request.gain.is_some()),
        ("elevation", request.elevation.is_some()),
    ]
    .into_iter()
    .filter(|(_, requested)| !requested)
    .try_for_each(|(field, _)| assert_arg_unset(&args, field, ACTION))
}

fn assert_asserted_location(
    args: &serde_json::Value,
    lat: Option<f64>,
    lon: Option<f64>,
    action: &'static str,
) -> Result<(), VerifyError> {
    let expected = hotspot::cell_for(lat, lon)
        .map_err(|err| ReadError::from(RequestError::Location(err)))?
        .map(u64::from);
    let actual = args["location"].as_u64();
    if actual != expected {
        return Err(ActionError::Value {
            action,
            field: "location",
            expected: format!("{expected:?}"),
            actual: format!("{actual:?}"),
        }
        .into());
    }
    Ok(())
}

/// Refuse a proposal that carries `methods` at the top level.
///
/// A proposal moves a multisig vault's funds inside an instruction that cannot
/// be read here, so it is held to carrying no such action of its own: without
/// that, a plain action returned in place of a proposal would move the
/// proposer's own funds unverified.
pub fn assert_wraps_no(
    txs: &[VersionedTransaction],
    program: KnownProgram,
    methods: &[&str],
    action: &'static str,
) -> Result<(), VerifyError> {
    if find_methods(txs, program, methods)?.is_empty() {
        return Ok(());
    }
    Err(ActionError::NotWrapped { action }.into())
}

/// The wrapped-action check for each action a proposal can carry.
pub mod wrapped {
    use super::*;

    macro_rules! wraps_no {
        ($name:ident, $program:expr, $methods:expr, $action:literal) => {
            #[doc = concat!("Refuse a proposal carrying a top-level ", $action, ".")]
            pub fn $name(txs: &[VersionedTransaction]) -> Result<(), VerifyError> {
                assert_wraps_no(txs, $program, $methods, $action)
            }
        };
    }

    wraps_no!(
        asset_transfer,
        KnownProgram::Bubblegum,
        ASSET_TRANSFER,
        "asset transfer"
    );
    wraps_no!(
        asset_burn,
        KnownProgram::Bubblegum,
        ASSET_BURN,
        "asset burn"
    );
    wraps_no!(
        dc_delegate,
        KnownProgram::DataCredits,
        DC_DELEGATE,
        "data-credits delegation"
    );
    wraps_no!(
        dc_burn,
        KnownProgram::DataCredits,
        DC_BURN,
        "data-credits burn"
    );
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            lookup_table::{load_accounts, tests::compiled_with_table},
            JUPITER_AGGREGATOR_V6,
        },
        *,
    };
    use crate::{
        blockchain_api::types::{DataOnlyNetwork, DeviceType, UpdateInfoFeePayer},
        solana_sdk::{
            instruction::{AccountMeta, Instruction},
            message::{Message, VersionedMessage},
        },
    };

    /// Discriminators as the shipped IDLs declare them. Written out rather than
    /// read from the same IDL the code reads, so a changed discriminator fails
    /// here instead of agreeing with itself.
    const D_ASSET_TRANSFER: [u8; 8] = [163, 52, 200, 231, 140, 3, 69, 186];
    const D_ASSET_BURN: [u8; 8] = [116, 110, 29, 56, 107, 219, 42, 93];
    const D_DC_MINT: [u8; 8] = [78, 109, 169, 132, 144, 94, 221, 57];
    const D_DC_DELEGATE: [u8; 8] = [154, 56, 226, 128, 162, 115, 226, 5];
    const D_DC_BURN: [u8; 8] = [129, 106, 43, 4, 52, 143, 102, 208];
    const D_UPDATE_IOT: [u8; 8] = [211, 235, 205, 29, 109, 86, 153, 39];
    const D_UPDATE_MOBILE: [u8; 8] = [207, 104, 82, 157, 193, 229, 73, 153];
    const D_ONBOARD_IOT: [u8; 8] = [98, 179, 127, 51, 58, 191, 174, 188];
    const D_ONBOARD_MOBILE: [u8; 8] = [30, 189, 229, 219, 123, 119, 62, 152];
    const D_ISSUE: [u8; 8] = [191, 96, 245, 46, 63, 73, 207, 17];
    const D_UPDATE_DESTINATION: [u8; 8] = [196, 237, 208, 178, 104, 7, 36, 14];
    const D_INIT_RECIPIENT: [u8; 8] = [216, 35, 51, 171, 152, 41, 62, 106];

    const ROUTER: &str = "13WvV82S7QN3VMzMSieiGxvuaPKknMtf213E5JmjeWTZ2wDHmYm";
    const HOTSPOT: &str = "13M8dUbxymE3xtiAXszRkGMmezMhBS8Li7wEsMojLdb4Sdxc4wc";
    const OTHER_HOTSPOT: &str = "13hgQjNsbdSETE4fm36i5nyQVBnRv19fmMjntG4rpZLsnv68xd8";
    const LAT: f64 = 37.7749;
    const LON: f64 = -122.4194;

    fn ix(program: KnownProgram, disc: [u8; 8], body: &[u8], accounts: &[Pubkey]) -> Instruction {
        let mut data = disc.to_vec();
        data.extend_from_slice(body);
        Instruction {
            program_id: program.id(),
            accounts: accounts
                .iter()
                .map(|key| AccountMeta::new(*key, false))
                .collect(),
            data,
        }
    }

    fn txn(payer: Pubkey, ixs: &[Instruction]) -> VersionedTransaction {
        VersionedTransaction {
            signatures: vec![],
            message: VersionedMessage::Legacy(Message::new(ixs, Some(&payer))),
        }
    }

    fn tx(
        program: KnownProgram,
        disc: [u8; 8],
        body: &[u8],
        accounts: &[Pubkey],
    ) -> VersionedTransaction {
        txn(accounts[0], &[ix(program, disc, body, accounts)])
    }

    /// The instructions of a fixture transaction, and its payer.
    fn parts(t: &VersionedTransaction) -> (Pubkey, Vec<Instruction>) {
        let VersionedMessage::Legacy(msg) = &t.message else {
            panic!("the fixtures build legacy messages");
        };
        let ixs = msg
            .instructions
            .iter()
            .map(|c| Instruction {
                program_id: msg.account_keys[usize::from(c.program_id_index)],
                accounts: c
                    .accounts
                    .iter()
                    .map(|i| AccountMeta::new(msg.account_keys[usize::from(*i)], false))
                    .collect(),
                data: c.data.clone(),
            })
            .collect();
        (msg.account_keys[0], ixs)
    }

    /// `t`, with `extra` after the action's own instruction.
    fn with(t: &VersionedTransaction, extra: Instruction) -> VersionedTransaction {
        let (payer, mut ixs) = parts(t);
        ixs.push(extra);
        txn(payer, &ixs)
    }

    /// `t`, with its instructions repeated: the action built twice in one
    /// transaction.
    fn doubled(t: &VersionedTransaction) -> VersionedTransaction {
        let (payer, ixs) = parts(t);
        txn(payer, &[ixs.clone(), ixs].concat())
    }

    /// Asserts `result` is an error matching `pattern`.
    macro_rules! assert_refused {
        ($result:expr, $pattern:pat $(if $guard:expr)?) => {{
            let err = $result.expect_err("the transaction must be refused");
            assert!(matches!(err, $pattern $(if $guard)?), "{err}");
        }};
    }

    /// `t` compiled against a lookup table holding `addresses`: as a builder
    /// returns it, and with its loaded accounts read.
    fn table_loaded(
        t: &VersionedTransaction,
        addresses: Vec<Pubkey>,
    ) -> (VersionedTransaction, VersionedTransaction) {
        let (payer, ixs) = parts(t);
        let (unread, tables) = compiled_with_table(&payer, &ixs, addresses);
        let read = load_accounts(&unread, &tables).expect("a readable table");
        (unread, read)
    }

    /// A System Program `Transfer` of `lamports` from `from` to a fresh key.
    fn sol_transfer(from: Pubkey, lamports: u64) -> Instruction {
        let mut data = 2u32.to_le_bytes().to_vec();
        data.extend_from_slice(&lamports.to_le_bytes());
        Instruction {
            program_id: KnownProgram::SystemProgram.id(),
            accounts: vec![
                AccountMeta::new(from, true),
                AccountMeta::new(Pubkey::new_unique(), false),
            ],
            data,
        }
    }

    fn compute_unit_limit(units: u32) -> Instruction {
        let mut data = vec![2u8];
        data.extend_from_slice(&units.to_le_bytes());
        Instruction {
            program_id: KnownProgram::ComputeBudget.id(),
            accounts: vec![],
            data,
        }
    }

    fn filler(n: usize) -> Vec<Pubkey> {
        (0..n).map(|_| Pubkey::new_unique()).collect()
    }

    fn hotspot(key: &str) -> helium_crypto::PublicKey {
        key.parse().expect("a valid hotspot key")
    }

    fn cell(lat: f64, lon: f64) -> u64 {
        u64::from(
            hotspot::cell_for(Some(lat), Some(lon))
                .expect("a valid coordinate")
                .expect("a cell"),
        )
    }

    fn opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
        match v {
            Some(v) => {
                out.push(1);
                out.extend_from_slice(&v.to_le_bytes());
            }
            None => out.push(0),
        }
    }

    fn opt_i32(out: &mut Vec<u8>, v: Option<i32>) {
        match v {
            Some(v) => {
                out.push(1);
                out.extend_from_slice(&v.to_le_bytes());
            }
            None => out.push(0),
        }
    }

    // --- contains-only ---------------------------------------------------

    #[test]
    fn every_checked_action_refuses_a_sol_transfer_beside_it() {
        // Each check must hold its transaction to the action alone; one that
        // only looked for its instruction would pass a builder that also
        // drains the signer.
        let w = Pubkey::new_unique();
        let t = Transfer::new(w, Pubkey::new_unique());
        let b = Burn::new(w);
        let asset = Pubkey::new_unique();
        type Check<'a> = Box<dyn Fn(&[VersionedTransaction]) -> Result<(), VerifyError> + 'a>;
        let checks: Vec<(&str, VersionedTransaction, Check)> = vec![
            (
                "asset transfer",
                t.tx(),
                Box::new(|txs| assert_asset_transfer(txs, &t.asset(), &t.owner, &t.recipient)),
            ),
            (
                "asset burn",
                b.tx(),
                Box::new(|txs| assert_asset_burn(txs, &b.asset(), &w)),
            ),
            (
                "dc mint",
                dc_mint_tx(w, w, Some(7), None),
                Box::new(|txs| assert_dc_mint(txs, &w, &w, &hnt(7))),
            ),
            (
                "dc delegate",
                dc_delegate_tx(w, ROUTER, 500),
                Box::new(|txs| assert_dc_delegate(txs, &w, ROUTER, 500)),
            ),
            (
                "dc burn",
                dc_burn_tx(w, 1),
                Box::new(|txs| assert_dc_burn(txs, &w, 1)),
            ),
            (
                "rewards destination",
                destination_tx(&asset, w, w),
                Box::new(|txs| assert_rewards_destination(txs, TOKEN, &asset, &w, &w)),
            ),
            (
                "hotspot issue",
                issue_tx(&hotspot(HOTSPOT), w),
                Box::new(|txs| assert_hotspot_issue(txs, &hotspot(HOTSPOT), &w)),
            ),
            (
                "hotspot onboard",
                home_onboard_tx(w),
                Box::new(|txs| assert_hotspot_onboard(txs, &w, &home_onboard_request(w))),
            ),
            (
                "hotspot update",
                home_update_tx(w),
                Box::new(|txs| assert_hotspot_update(txs, &w, &home_update_request(w))),
            ),
        ];
        for (name, built, check) in checks {
            check(std::slice::from_ref(&built))
                .unwrap_or_else(|err| panic!("{name}: the action alone must pass: {err}"));
            let drained = with(&built, sol_transfer(w, 1_000_000_000));
            let err = check(std::slice::from_ref(&drained))
                .expect_err("a SOL transfer beside the action must be refused");
            assert!(
                matches!(err, VerifyError::Invocation(InvocationError::UnexpectedProgram { program }) if program == KnownProgram::SystemProgram.id()),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn compute_budget_beside_the_action_is_accepted() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let built = with(&t.tx(), compute_unit_limit(200_000));
        assert_asset_transfer(&[built], &t.asset(), &t.owner, &t.recipient)
            .expect("compute budget carries no intent");
    }

    #[test]
    fn a_second_transaction_holding_only_compute_budget_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let budget = txn(t.owner, &[compute_unit_limit(200_000)]);
        assert_refused!(
            assert_asset_transfer(&[t.tx(), budget], &t.asset(), &t.owner, &t.recipient),
            VerifyError::Envelope(EnvelopeError::TransactionCount { found: 2 })
        );
    }

    #[test]
    fn another_method_of_the_same_program_beside_the_action_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let burn = ix(
            KnownProgram::Bubblegum,
            D_ASSET_BURN,
            &[],
            &[Pubkey::new_unique(), t.owner, t.owner],
        );
        assert_refused!(
            assert_asset_transfer(&[with(&t.tx(), burn)], &t.asset(), &t.owner, &t.recipient),
            VerifyError::Invocation(InvocationError::UnexpectedInstruction { tag: Some(116), .. })
        );
    }

    #[test]
    fn an_instruction_of_the_program_that_names_no_method_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let unnamed = Instruction {
            program_id: KnownProgram::Bubblegum.id(),
            accounts: vec![],
            data: vec![1, 2, 3],
        };
        assert_refused!(
            assert_asset_transfer(
                &[with(&t.tx(), unnamed)],
                &t.asset(),
                &t.owner,
                &t.recipient
            ),
            VerifyError::Invocation(InvocationError::UnexpectedInstruction { tag: Some(1), .. })
        );
    }

    // --- asset transfer -------------------------------------------------

    struct Transfer {
        owner: Pubkey,
        recipient: Pubkey,
        tree: Pubkey,
        nonce: u64,
    }

    impl Transfer {
        fn new(owner: Pubkey, recipient: Pubkey) -> Self {
            Self {
                owner,
                recipient,
                tree: Pubkey::new_unique(),
                nonce: 42,
            }
        }

        fn asset(&self) -> Pubkey {
            asset::id_for_leaf(&self.tree, self.nonce)
        }

        fn tx(&self) -> VersionedTransaction {
            let mut a = vec![
                Pubkey::new_unique(),
                self.owner,
                self.owner,
                self.recipient,
                self.tree,
            ];
            a.extend(filler(3));
            tx(
                KnownProgram::Bubblegum,
                D_ASSET_TRANSFER,
                &leaf_args(self.nonce),
                &a,
            )
        }
    }

    /// The arguments of a Bubblegum leaf instruction at `nonce`: root,
    /// data_hash, creator_hash, nonce, index.
    fn leaf_args(nonce: u64) -> Vec<u8> {
        let mut body = vec![0u8; 32 * 3];
        body.extend_from_slice(&nonce.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body
    }

    #[test]
    fn a_bubblegum_asset_id_is_derived_as_on_chain() {
        // A mainnet compressed asset with the tree and leaf DAS reports for it,
        // so the derivation is checked against chain rather than against itself.
        let tree: Pubkey = "C9gqeeZZFMUFQBZ2X6MoFVn1sUhphkwQ4BKwGqktu9RR"
            .parse()
            .expect("a tree address");
        let on_chain: Pubkey = "CHkA18nw3Ahw49qktAaURGhuWyZnRZsTWsHjHFt2NMqa"
            .parse()
            .expect("an asset address");
        assert_eq!(asset::id_for_leaf(&tree, 141_495), on_chain);
    }

    #[test]
    fn an_asset_transfer_to_the_requested_recipient_is_accepted() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        assert_asset_transfer(&[t.tx()], &t.asset(), &t.owner, &t.recipient)
            .expect("the requested transfer");
    }

    #[test]
    fn an_asset_transfer_elsewhere_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_asset_transfer(&[t.tx()], &t.asset(), &t.owner, &Pubkey::new_unique()),
            VerifyError::Action(ActionError::Account {
                role: "recipient",
                ..
            })
        );
    }

    #[test]
    fn an_asset_transfer_of_someone_elses_asset_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_asset_transfer(&[t.tx()], &t.asset(), &Pubkey::new_unique(), &t.recipient),
            VerifyError::Action(ActionError::Account {
                role: "current owner",
                ..
            })
        );
    }

    #[test]
    fn an_asset_transfer_of_another_asset_of_the_owner_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let requested = t.asset();
        let moved = Transfer { nonce: 43, ..t };
        assert_refused!(
            assert_asset_transfer(&[moved.tx()], &requested, &moved.owner, &moved.recipient),
            VerifyError::Action(ActionError::Account { role: "asset", .. })
        );
    }

    #[test]
    fn an_asset_transfer_in_another_tree_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let requested = t.asset();
        let moved = Transfer {
            tree: Pubkey::new_unique(),
            ..t
        };
        assert_refused!(
            assert_asset_transfer(&[moved.tx()], &requested, &moved.owner, &moved.recipient),
            VerifyError::Action(ActionError::Account { role: "asset", .. })
        );
    }

    #[test]
    fn an_asset_transfer_whose_tree_is_loaded_from_a_lookup_table_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let mut built = t.tx();
        if let VersionedMessage::Legacy(msg) = &mut built.message {
            msg.instructions[0].accounts[TRANSFER_TREE_INDEX] = 99;
        }
        assert_refused!(
            assert_asset_transfer(&[built], &t.asset(), &t.owner, &t.recipient),
            VerifyError::Invocation(InvocationError::NotListed { .. })
        );
    }

    #[test]
    fn an_asset_transfer_whose_leaf_cannot_be_read_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let mut a = vec![Pubkey::new_unique(), t.owner, t.owner, t.recipient, t.tree];
        a.extend(filler(3));
        let built = tx(KnownProgram::Bubblegum, D_ASSET_TRANSFER, &[0, 1, 2], &a);
        assert_refused!(
            assert_asset_transfer(&[built], &t.asset(), &t.owner, &t.recipient),
            VerifyError::Read(ReadError::Arguments { .. })
        );
    }

    #[test]
    fn no_transaction_at_all_is_refused() {
        let (w, r) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_asset_transfer(&[], &Pubkey::new_unique(), &w, &r),
            VerifyError::Envelope(EnvelopeError::TransactionCount { found: 0 })
        );
    }

    #[test]
    fn a_transaction_without_the_asset_transfer_is_refused() {
        let (w, r) = (Pubkey::new_unique(), Pubkey::new_unique());
        let budget_only = txn(w, &[compute_unit_limit(200_000)]);
        assert_refused!(
            assert_asset_transfer(&[budget_only], &Pubkey::new_unique(), &w, &r),
            VerifyError::Action(ActionError::Count { found: 0, .. })
        );
    }

    #[test]
    fn a_second_asset_transfer_in_the_transaction_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_asset_transfer(&[doubled(&t.tx())], &t.asset(), &t.owner, &t.recipient),
            VerifyError::Action(ActionError::Count { found: 2, .. })
        );
    }

    #[test]
    fn the_swap_route_program_is_named_rather_than_shown_as_an_address() {
        // The review line a caller reads before authorizing a swap renders a
        // program by `KnownProgram::name`, so an aggregator missing from that
        // enum appears as raw base58 -- unreadable for the one program that
        // decides what the swap does.
        let program = KnownProgram::from_pubkey(&JUPITER_AGGREGATOR_V6)
            .expect("the swap aggregator is a known program");
        assert_eq!(program.name(), "jupiter_v6");
    }

    #[test]
    fn a_proposal_carrying_an_asset_transfer_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            wrapped::asset_transfer(&[t.tx()]),
            VerifyError::Action(ActionError::NotWrapped { .. })
        );
        wrapped::asset_transfer(&[]).expect("a proposal that wraps its transfer");
    }

    // --- asset burn -----------------------------------------------------

    struct Burn {
        owner: Pubkey,
        tree: Pubkey,
        nonce: u64,
    }

    impl Burn {
        fn new(owner: Pubkey) -> Self {
            Self {
                owner,
                tree: Pubkey::new_unique(),
                nonce: 7,
            }
        }

        fn asset(&self) -> Pubkey {
            asset::id_for_leaf(&self.tree, self.nonce)
        }

        fn tx(&self) -> VersionedTransaction {
            let mut a = vec![Pubkey::new_unique(), self.owner, self.owner, self.tree];
            a.extend(filler(3));
            tx(
                KnownProgram::Bubblegum,
                D_ASSET_BURN,
                &leaf_args(self.nonce),
                &a,
            )
        }
    }

    #[test]
    fn an_asset_burn_of_an_owned_asset_is_accepted() {
        let b = Burn::new(Pubkey::new_unique());
        assert_asset_burn(&[b.tx()], &b.asset(), &b.owner).expect("an owned asset");
    }

    #[test]
    fn an_asset_burn_of_someone_elses_asset_is_refused() {
        let b = Burn::new(Pubkey::new_unique());
        assert_refused!(
            assert_asset_burn(&[b.tx()], &b.asset(), &Pubkey::new_unique()),
            VerifyError::Action(ActionError::Account { role: "owner", .. })
        );
    }

    #[test]
    fn an_asset_burn_of_another_asset_of_the_owner_is_refused() {
        let b = Burn::new(Pubkey::new_unique());
        let requested = b.asset();
        let other = Burn { nonce: 8, ..b };
        assert_refused!(
            assert_asset_burn(&[other.tx()], &requested, &other.owner),
            VerifyError::Action(ActionError::Account { role: "asset", .. })
        );
    }

    #[test]
    fn a_transaction_burning_two_assets_is_refused() {
        let b = Burn::new(Pubkey::new_unique());
        assert_refused!(
            assert_asset_burn(&[doubled(&b.tx())], &b.asset(), &b.owner),
            VerifyError::Action(ActionError::Count { found: 2, .. })
        );
    }

    #[test]
    fn a_proposal_carrying_an_asset_burn_is_refused() {
        assert_refused!(
            wrapped::asset_burn(&[Burn::new(Pubkey::new_unique()).tx()]),
            VerifyError::Action(ActionError::NotWrapped { .. })
        );
    }

    // --- dc mint --------------------------------------------------------

    /// A mint to `recipient` for `owner`, setting the HNT and DC amounts as given.
    fn dc_mint_tx(
        recipient: Pubkey,
        owner: Pubkey,
        hnt: Option<u64>,
        dc: Option<u64>,
    ) -> VersionedTransaction {
        let mut body = Vec::new();
        opt_u64(&mut body, hnt);
        opt_u64(&mut body, dc);
        let mut a = filler(4);
        a.push(recipient);
        a.push(owner);
        a.extend(filler(2));
        tx(KnownProgram::DataCredits, D_DC_MINT, &body, &a)
    }

    fn hnt(amount: u64) -> TokenAmount {
        TokenAmount::from_u64(Token::Hnt, amount)
    }

    fn dc(amount: u64) -> TokenAmount {
        TokenAmount::from_u64(Token::Dc, amount)
    }

    #[test]
    fn a_dc_mint_of_the_requested_hnt_amount_to_the_requested_payee_is_accepted() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_dc_mint(&[dc_mint_tx(p, w, Some(5), None)], &w, &p, &hnt(5))
            .expect("the requested mint");
    }

    #[test]
    fn a_dc_mint_of_the_requested_dc_amount_is_accepted() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_dc_mint(&[dc_mint_tx(p, w, None, Some(5))], &w, &p, &dc(5))
            .expect("the requested mint");
    }

    #[test]
    fn a_dc_mint_credited_elsewhere_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        let built = dc_mint_tx(Pubkey::new_unique(), w, Some(5), None);
        assert_refused!(
            assert_dc_mint(&[built], &w, &p, &hnt(5)),
            VerifyError::Action(ActionError::Account {
                role: "recipient",
                ..
            })
        );
    }

    #[test]
    fn a_dc_mint_paid_by_another_wallet_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        let built = dc_mint_tx(p, Pubkey::new_unique(), Some(5), None);
        assert_refused!(
            assert_dc_mint(&[built], &w, &p, &hnt(5)),
            VerifyError::Action(ActionError::Account { role: "payer", .. })
        );
    }

    #[test]
    fn a_dc_mint_of_another_hnt_amount_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_dc_mint(&[dc_mint_tx(p, w, Some(9), None)], &w, &p, &hnt(5)),
            VerifyError::Action(ActionError::Value {
                field: "hnt_amount",
                ..
            })
        );
    }

    #[test]
    fn a_dc_mint_of_another_dc_amount_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_dc_mint(&[dc_mint_tx(p, w, None, Some(9))], &w, &p, &dc(5)),
            VerifyError::Action(ActionError::Value {
                field: "dc_amount",
                ..
            })
        );
    }

    #[test]
    fn a_dc_mint_also_setting_the_dc_amount_of_a_requested_hnt_amount_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_dc_mint(&[dc_mint_tx(p, w, Some(5), Some(9))], &w, &p, &hnt(5)),
            VerifyError::Action(ActionError::Unrequested {
                field: "dc_amount",
                ..
            })
        );
    }

    #[test]
    fn a_dc_mint_also_setting_the_hnt_amount_of_a_requested_dc_amount_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_refused!(
            assert_dc_mint(&[dc_mint_tx(p, w, Some(9), Some(5))], &w, &p, &dc(5)),
            VerifyError::Action(ActionError::Unrequested {
                field: "hnt_amount",
                ..
            })
        );
    }

    #[test]
    fn a_dc_mint_requested_in_another_token_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        let sol = TokenAmount::from_u64(Token::Sol, 5);
        assert_refused!(
            assert_dc_mint(&[dc_mint_tx(p, w, Some(5), None)], &w, &p, &sol),
            VerifyError::Read(ReadError::Request(RequestError::MintAmount))
        );
    }

    // --- dc delegate ----------------------------------------------------

    fn dc_delegate_tx(sub_dao: Pubkey, router: &str, amount: u64) -> VersionedTransaction {
        let mut body = amount.to_le_bytes().to_vec();
        body.extend_from_slice(&(router.len() as u32).to_le_bytes());
        body.extend_from_slice(router.as_bytes());
        let mut a = filler(4);
        a.push(sub_dao);
        a.extend(filler(1));
        tx(KnownProgram::DataCredits, D_DC_DELEGATE, &body, &a)
    }

    #[test]
    fn the_requested_delegation_is_accepted() {
        let sd = Pubkey::new_unique();
        assert_dc_delegate(&[dc_delegate_tx(sd, ROUTER, 500)], &sd, ROUTER, 500)
            .expect("the requested delegation");
    }

    #[test]
    fn a_delegation_whose_sub_dao_is_loaded_from_a_lookup_table_is_accepted() {
        let sd = Pubkey::new_unique();
        let (unread, read) = table_loaded(&dc_delegate_tx(sd, ROUTER, 500), vec![sd]);
        assert_refused!(
            assert_dc_delegate(&[unread], &sd, ROUTER, 500),
            VerifyError::Invocation(InvocationError::NotListed { .. })
        );
        assert_dc_delegate(&[read], &sd, ROUTER, 500).expect("the requested delegation");
    }

    #[test]
    fn a_delegation_loading_another_subdao_from_a_lookup_table_is_refused() {
        let (sd, other) = (Pubkey::new_unique(), Pubkey::new_unique());
        // The table holds the requested sub-dao too, so what is refused is the
        // entry the transaction loads.
        let (_, read) = table_loaded(&dc_delegate_tx(other, ROUTER, 500), vec![sd, other]);
        assert_refused!(
            assert_dc_delegate(&[read], &sd, ROUTER, 500),
            VerifyError::Action(ActionError::Account {
                role: "sub-dao",
                actual,
                ..
            }) if actual == other
        );
    }

    #[test]
    fn a_delegation_to_another_router_is_refused() {
        let sd = Pubkey::new_unique();
        assert_refused!(
            assert_dc_delegate(&[dc_delegate_tx(sd, HOTSPOT, 500)], &sd, ROUTER, 500),
            VerifyError::Action(ActionError::Value {
                field: "router key",
                ..
            })
        );
    }

    #[test]
    fn a_delegation_of_another_amount_is_refused() {
        let sd = Pubkey::new_unique();
        assert_refused!(
            assert_dc_delegate(&[dc_delegate_tx(sd, ROUTER, 999)], &sd, ROUTER, 500),
            VerifyError::Action(ActionError::Value {
                field: "amount",
                ..
            })
        );
    }

    #[test]
    fn a_delegation_to_another_subdao_is_refused() {
        assert_refused!(
            assert_dc_delegate(
                &[dc_delegate_tx(Pubkey::new_unique(), ROUTER, 500)],
                &Pubkey::new_unique(),
                ROUTER,
                500,
            ),
            VerifyError::Action(ActionError::Account {
                role: "sub-dao",
                ..
            })
        );
    }

    #[test]
    fn a_delegation_whose_arguments_do_not_decode_is_refused_as_unreadable() {
        // Every other check passes, so the refusal under test is the one that runs.
        let sd = Pubkey::new_unique();
        let mut a = filler(4);
        a.push(sd);
        a.extend(filler(1));
        let t = tx(KnownProgram::DataCredits, D_DC_DELEGATE, &[0, 1, 2], &a);
        assert_refused!(
            assert_dc_delegate(&[t], &sd, ROUTER, 500),
            VerifyError::Read(ReadError::Arguments { .. })
        );
    }

    // --- dc burn --------------------------------------------------------

    fn dc_burn_tx(owner: Pubkey, amount: u64) -> VersionedTransaction {
        let mut a = filler(2);
        a.push(owner);
        a.extend(filler(1));
        tx(
            KnownProgram::DataCredits,
            D_DC_BURN,
            &amount.to_le_bytes(),
            &a,
        )
    }

    #[test]
    fn the_requested_dc_burn_is_accepted() {
        let w = Pubkey::new_unique();
        assert_dc_burn(&[dc_burn_tx(w, 1_000)], &w, 1_000).expect("the requested burn");
    }

    #[test]
    fn a_dc_burn_of_another_amount_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_dc_burn(&[dc_burn_tx(w, 9_999)], &w, 1_000),
            VerifyError::Action(ActionError::Value {
                field: "amount",
                ..
            })
        );
    }

    #[test]
    fn a_dc_burn_of_another_wallets_credits_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_dc_burn(&[dc_burn_tx(Pubkey::new_unique(), 1_000)], &w, 1_000),
            VerifyError::Action(ActionError::Account { role: "holder", .. })
        );
    }

    #[test]
    fn a_proposal_carrying_a_dc_burn_or_delegation_is_refused() {
        let w = Pubkey::new_unique();
        assert!(wrapped::dc_burn(&[dc_burn_tx(w, 1)]).is_err());
        assert!(wrapped::dc_delegate(&[dc_delegate_tx(w, ROUTER, 1)]).is_err());
    }

    // --- rewards destination --------------------------------------------

    const TOKEN: ClaimableToken = ClaimableToken::Iot;

    /// An update of `asset`'s recipient account, naming `owner` and `destination`.
    fn destination_ix(asset: &Pubkey, owner: Pubkey, destination: Pubkey) -> Instruction {
        ix(
            KnownProgram::LazyDistributor,
            D_UPDATE_DESTINATION,
            &[],
            &[TOKEN.recipient_key(asset), owner, destination],
        )
    }

    fn destination_tx(asset: &Pubkey, owner: Pubkey, destination: Pubkey) -> VersionedTransaction {
        txn(owner, &[destination_ix(asset, owner, destination)])
    }

    fn init_recipient_ix(payer: Pubkey, recipient: Pubkey) -> Instruction {
        let mut a = vec![payer, Pubkey::new_unique(), recipient];
        a.extend(filler(3));
        ix(KnownProgram::LazyDistributor, D_INIT_RECIPIENT, &[], &a)
    }

    #[test]
    fn the_requested_rewards_destination_is_accepted() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        assert_rewards_destination(&[destination_tx(&a, w, d)], TOKEN, &a, &w, &d)
            .expect("the requested redirect");
    }

    #[test]
    fn a_cleared_rewards_destination_loaded_from_a_lookup_table_is_accepted() {
        // The default key a destination is cleared to is the System Program's,
        // which the common lookup table holds.
        let (w, a) = (Pubkey::new_unique(), Pubkey::new_unique());
        let cleared = Pubkey::default();
        let (unread, read) = table_loaded(&destination_tx(&a, w, cleared), vec![cleared]);
        assert_refused!(
            assert_rewards_destination(&[unread], TOKEN, &a, &w, &cleared),
            VerifyError::Invocation(InvocationError::NotListed { .. })
        );
        assert_rewards_destination(&[read], TOKEN, &a, &w, &cleared).expect("the requested clear");
    }

    #[test]
    fn a_rewards_destination_creating_its_own_recipient_is_accepted() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = txn(
            w,
            &[
                init_recipient_ix(w, TOKEN.recipient_key(&a)),
                destination_ix(&a, w, d),
            ],
        );
        assert_rewards_destination(&[built], TOKEN, &a, &w, &d)
            .expect("the recipient the update needs");
    }

    #[test]
    fn a_rewards_destination_creating_another_recipient_is_refused() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = txn(
            w,
            &[
                init_recipient_ix(w, TOKEN.recipient_key(&Pubkey::new_unique())),
                destination_ix(&a, w, d),
            ],
        );
        assert_refused!(
            assert_rewards_destination(&[built], TOKEN, &a, &w, &d),
            VerifyError::Action(ActionError::Account {
                role: "initialized recipient",
                ..
            })
        );
    }

    #[test]
    fn a_rewards_destination_updating_another_assets_recipient_is_refused() {
        let (w, d) = (Pubkey::new_unique(), Pubkey::new_unique());
        let built = destination_tx(&Pubkey::new_unique(), w, d);
        assert_refused!(
            assert_rewards_destination(&[built], TOKEN, &Pubkey::new_unique(), &w, &d),
            VerifyError::Action(ActionError::Account {
                role: "recipient",
                ..
            })
        );
    }

    #[test]
    fn a_rewards_destination_updating_another_tokens_recipient_is_refused() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = destination_tx(&a, w, d);
        assert_refused!(
            assert_rewards_destination(&[built], ClaimableToken::Mobile, &a, &w, &d),
            VerifyError::Action(ActionError::Account {
                role: "recipient",
                ..
            })
        );
    }

    #[test]
    fn a_rewards_destination_for_several_lazy_distributors_is_refused() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        assert_refused!(
            assert_rewards_destination(&[doubled(&destination_tx(&a, w, d))], TOKEN, &a, &w, &d),
            VerifyError::Action(ActionError::Count { found: 2, .. })
        );
    }

    #[test]
    fn a_redirected_rewards_destination_is_refused() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = destination_tx(&a, w, Pubkey::new_unique());
        assert_refused!(
            assert_rewards_destination(&[built], TOKEN, &a, &w, &d),
            VerifyError::Action(ActionError::Account {
                role: "destination",
                ..
            })
        );
    }

    #[test]
    fn a_rewards_redirect_authorized_by_another_wallet_is_refused() {
        let (w, d, a) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = destination_tx(&a, Pubkey::new_unique(), d);
        assert_refused!(
            assert_rewards_destination(&[built], TOKEN, &a, &w, &d),
            VerifyError::Action(ActionError::Account {
                role: "authority",
                ..
            })
        );
    }

    // --- hotspot issue / onboard / update -------------------------------

    fn issue_tx(hotspot: &helium_crypto::PublicKey, recipient: Pubkey) -> VersionedTransaction {
        let mut a = filler(8);
        a.push(Dao::Hnt.entity_key_to_kta_key(hotspot));
        a.extend(filler(1));
        a.push(recipient);
        tx(KnownProgram::HeliumEntityManager, D_ISSUE, &[], &a)
    }

    #[test]
    fn a_hotspot_issued_to_this_wallet_is_accepted() {
        let w = Pubkey::new_unique();
        let h = hotspot(HOTSPOT);
        assert_hotspot_issue(&[issue_tx(&h, w)], &h, &w).expect("issued here");
    }

    #[test]
    fn a_hotspot_issued_elsewhere_is_refused() {
        let w = Pubkey::new_unique();
        let h = hotspot(HOTSPOT);
        assert_refused!(
            assert_hotspot_issue(&[issue_tx(&h, Pubkey::new_unique())], &h, &w),
            VerifyError::Action(ActionError::Account {
                role: "recipient",
                ..
            })
        );
    }

    #[test]
    fn another_hotspot_issued_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_issue(
                &[issue_tx(&hotspot(OTHER_HOTSPOT), w)],
                &hotspot(HOTSPOT),
                &w
            ),
            VerifyError::Action(ActionError::Account {
                role: "key-to-asset",
                ..
            })
        );
    }

    fn onboard_request(
        owner: Pubkey,
        hotspot: &str,
        lat: Option<f64>,
        lng: Option<f64>,
    ) -> OnboardDataOnlyHotspotRequest {
        OnboardDataOnlyHotspotRequest {
            wallet_address: owner.to_string(),
            network: DataOnlyNetwork::Iot,
            hotspot_address: hotspot.to_string(),
            lat,
            lng,
            elevation: None,
            gain: None,
        }
    }

    fn onboard_tx(info: Pubkey, owner: Pubkey, location: Option<u64>) -> VersionedTransaction {
        let mut body = vec![0u8; 32 * 3];
        body.extend_from_slice(&0u32.to_le_bytes());
        opt_u64(&mut body, location);
        body.push(0); // elevation
        body.push(0); // gain
        let mut a = filler(2);
        a.push(info);
        a.push(owner);
        tx(KnownProgram::HeliumEntityManager, D_ONBOARD_IOT, &body, &a)
    }

    fn iot_info(key: &str) -> Pubkey {
        SubDao::Iot.info_key(&hotspot(key))
    }

    /// An IoT onboard of `HOTSPOT` for `owner` at the location of `LAT`, `LON`,
    /// and the request that asks for it.
    fn home_onboard_tx(owner: Pubkey) -> VersionedTransaction {
        onboard_tx(iot_info(HOTSPOT), owner, Some(cell(LAT, LON)))
    }

    fn home_onboard_request(owner: Pubkey) -> OnboardDataOnlyHotspotRequest {
        onboard_request(owner, HOTSPOT, Some(LAT), Some(LON))
    }

    /// A Mobile onboard: no elevation or gain follow the location.
    fn mobile_onboard_tx(
        info: Pubkey,
        owner: Pubkey,
        location: Option<u64>,
    ) -> VersionedTransaction {
        let mut body = vec![0u8; 32 * 3];
        body.extend_from_slice(&0u32.to_le_bytes());
        opt_u64(&mut body, location);
        let mut a = filler(2);
        a.push(info);
        a.push(owner);
        tx(
            KnownProgram::HeliumEntityManager,
            D_ONBOARD_MOBILE,
            &body,
            &a,
        )
    }

    #[test]
    fn an_onboard_at_the_asserted_location_is_accepted() {
        let w = Pubkey::new_unique();
        assert_hotspot_onboard(&[home_onboard_tx(w)], &w, &home_onboard_request(w))
            .expect("the asserted location");
    }

    #[test]
    fn a_mobile_onboard_at_the_asserted_location_is_accepted() {
        let w = Pubkey::new_unique();
        let info = SubDao::Mobile.info_key(&hotspot(HOTSPOT));
        let request = OnboardDataOnlyHotspotRequest {
            network: DataOnlyNetwork::Mobile,
            ..home_onboard_request(w)
        };
        assert_hotspot_onboard(
            &[mobile_onboard_tx(info, w, Some(cell(LAT, LON)))],
            &w,
            &request,
        )
        .expect("the asserted location");
    }

    #[test]
    fn an_onboard_at_another_location_is_refused() {
        let w = Pubkey::new_unique();
        let built = onboard_tx(iot_info(HOTSPOT), w, Some(cell(51.5074, -0.1278)));
        assert_refused!(
            assert_hotspot_onboard(&[built], &w, &home_onboard_request(w)),
            VerifyError::Action(ActionError::Value {
                field: "location",
                ..
            })
        );
    }

    #[test]
    fn an_onboard_for_another_owner_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_onboard(
                &[home_onboard_tx(Pubkey::new_unique())],
                &w,
                &home_onboard_request(w)
            ),
            VerifyError::Action(ActionError::Account { role: "owner", .. })
        );
    }

    #[test]
    fn an_onboard_of_another_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        let built = onboard_tx(iot_info(OTHER_HOTSPOT), w, Some(cell(LAT, LON)));
        assert_refused!(
            assert_hotspot_onboard(&[built], &w, &home_onboard_request(w)),
            VerifyError::Action(ActionError::Account {
                role: "hotspot info",
                ..
            })
        );
    }

    #[test]
    fn an_onboard_to_another_network_is_refused() {
        let w = Pubkey::new_unique();
        let mobile = OnboardDataOnlyHotspotRequest {
            network: DataOnlyNetwork::Mobile,
            ..home_onboard_request(w)
        };
        assert_refused!(
            assert_hotspot_onboard(&[home_onboard_tx(w)], &w, &mobile),
            VerifyError::Invocation(InvocationError::UnexpectedInstruction { .. })
        );
    }

    #[test]
    fn an_onboard_request_naming_no_readable_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_onboard(
                &[home_onboard_tx(w)],
                &w,
                &onboard_request(w, "not-a-key", Some(LAT), Some(LON))
            ),
            VerifyError::Read(ReadError::Request(RequestError::HotspotKey(_)))
        );
    }

    #[test]
    fn an_onboard_request_with_half_a_location_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_onboard(
                &[home_onboard_tx(w)],
                &w,
                &onboard_request(w, HOTSPOT, Some(LAT), None)
            ),
            VerifyError::Read(ReadError::Request(RequestError::Location(_)))
        );
    }

    #[test]
    fn an_onboard_asserting_an_unrequested_location_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_onboard(
                &[home_onboard_tx(w)],
                &w,
                &onboard_request(w, HOTSPOT, None, None)
            ),
            VerifyError::Action(ActionError::Value {
                field: "location",
                ..
            })
        );
    }

    fn update_request(
        owner: Pubkey,
        hotspot: &str,
        location: Option<(f64, f64)>,
        gain: Option<f64>,
        elevation: Option<f64>,
    ) -> UpdateInfoRequest {
        UpdateInfoRequest {
            device_type: DeviceType::Iot,
            entity_pub_key: hotspot.to_string(),
            wallet_address: owner.to_string(),
            location: location.map(|(lat, lng)| LatLng { lat, lng }),
            gain,
            elevation,
            azimuth: None,
            fee_payer: UpdateInfoFeePayer::Owner,
            deployment_info: None,
        }
    }

    fn update_tx(
        info: Pubkey,
        owner: Pubkey,
        location: Option<u64>,
        elevation: Option<i32>,
        gain: Option<i32>,
    ) -> VersionedTransaction {
        let mut body = Vec::new();
        opt_u64(&mut body, location);
        opt_i32(&mut body, elevation);
        opt_i32(&mut body, gain);
        body.extend_from_slice(&[0u8; 32 * 3]);
        body.extend_from_slice(&0u32.to_le_bytes());
        let mut a = filler(2);
        a.push(info);
        a.push(owner);
        tx(KnownProgram::HeliumEntityManager, D_UPDATE_IOT, &body, &a)
    }

    /// An IoT update of `HOTSPOT` for `owner` to the location of `LAT`, `LON`
    /// with no gain or elevation, and the request that asks for it.
    fn home_update_tx(owner: Pubkey) -> VersionedTransaction {
        update_tx(iot_info(HOTSPOT), owner, Some(cell(LAT, LON)), None, None)
    }

    fn home_update_request(owner: Pubkey) -> UpdateInfoRequest {
        update_request(owner, HOTSPOT, Some((LAT, LON)), None, None)
    }

    /// A Mobile update: the location, with no gain or elevation to set.
    fn mobile_update_tx(
        info: Pubkey,
        owner: Pubkey,
        location: Option<u64>,
    ) -> VersionedTransaction {
        let mut body = Vec::new();
        opt_u64(&mut body, location);
        body.extend_from_slice(&[0u8; 32 * 3]);
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(0); // deployment info
        let mut a = filler(2);
        a.push(info);
        a.push(owner);
        tx(
            KnownProgram::HeliumEntityManager,
            D_UPDATE_MOBILE,
            &body,
            &a,
        )
    }

    #[test]
    fn the_requested_hotspot_update_is_accepted() {
        let w = Pubkey::new_unique();
        assert_hotspot_update(&[home_update_tx(w)], &w, &home_update_request(w))
            .expect("the requested assertion");
    }

    #[test]
    fn the_requested_mobile_hotspot_update_is_accepted() {
        let w = Pubkey::new_unique();
        let info = SubDao::Mobile.info_key(&hotspot(HOTSPOT));
        let request = UpdateInfoRequest {
            device_type: DeviceType::Mobile,
            ..home_update_request(w)
        };
        assert_hotspot_update(
            &[mobile_update_tx(info, w, Some(cell(LAT, LON)))],
            &w,
            &request,
        )
        .expect("the requested assertion");
    }

    #[test]
    fn an_update_at_another_location_is_refused() {
        let w = Pubkey::new_unique();
        let built = update_tx(
            iot_info(HOTSPOT),
            w,
            Some(cell(51.5074, -0.1278)),
            None,
            None,
        );
        assert_refused!(
            assert_hotspot_update(&[built], &w, &home_update_request(w)),
            VerifyError::Action(ActionError::Value {
                field: "location",
                ..
            })
        );
    }

    #[test]
    fn an_update_setting_a_gain_that_was_not_requested_is_refused() {
        let w = Pubkey::new_unique();
        let built = update_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)), None, Some(30));
        assert_refused!(
            assert_hotspot_update(&[built], &w, &home_update_request(w)),
            VerifyError::Action(ActionError::Unrequested { field: "gain", .. })
        );
    }

    #[test]
    fn an_update_setting_an_elevation_that_was_not_requested_is_refused() {
        let w = Pubkey::new_unique();
        let built = update_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)), Some(10), None);
        assert_refused!(
            assert_hotspot_update(
                &[built],
                &w,
                &update_request(w, HOTSPOT, Some((LAT, LON)), Some(3.0), None)
            ),
            VerifyError::Action(ActionError::Unrequested {
                field: "elevation",
                ..
            })
        );
    }

    #[test]
    fn an_update_setting_a_gain_that_was_requested_is_accepted() {
        // The value is the service's to convert; only its presence is checked.
        let w = Pubkey::new_unique();
        let built = update_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)), None, Some(30));
        assert_hotspot_update(
            &[built],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), Some(3.0), None),
        )
        .expect("a requested gain");
    }

    #[test]
    fn an_update_for_another_owner_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_update(
                &[home_update_tx(Pubkey::new_unique())],
                &w,
                &home_update_request(w)
            ),
            VerifyError::Action(ActionError::Account { role: "owner", .. })
        );
    }

    #[test]
    fn an_update_of_another_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        let built = update_tx(iot_info(OTHER_HOTSPOT), w, Some(cell(LAT, LON)), None, None);
        assert_refused!(
            assert_hotspot_update(&[built], &w, &home_update_request(w)),
            VerifyError::Action(ActionError::Account {
                role: "hotspot info",
                ..
            })
        );
    }

    #[test]
    fn an_update_on_another_network_is_refused() {
        let w = Pubkey::new_unique();
        let mobile = UpdateInfoRequest {
            device_type: DeviceType::Mobile,
            ..home_update_request(w)
        };
        assert_refused!(
            assert_hotspot_update(&[home_update_tx(w)], &w, &mobile),
            VerifyError::Invocation(InvocationError::UnexpectedInstruction { .. })
        );
    }

    #[test]
    fn a_second_update_in_the_transaction_is_refused() {
        let w = Pubkey::new_unique();
        assert_refused!(
            assert_hotspot_update(&[doubled(&home_update_tx(w))], &w, &home_update_request(w)),
            VerifyError::Action(ActionError::Count { found: 2, .. })
        );
    }
}
