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

use super::{find_methods, instruction_program, NamedInstruction, VerifyError};
use crate::{
    blockchain_api::types::{LatLng, OnboardDataOnlyHotspotRequest, UpdateInfoRequest},
    dao::{Dao, SubDao},
    hotspot,
    keypair::Pubkey,
    programs::KnownProgram,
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
/// whose HNT pays for it at index 5.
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

impl Action<'_> {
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
                    return Err(VerifyError::UnexpectedProgram { program });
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
                    Err(VerifyError::UnexpectedInstruction {
                        program,
                        tag: ix.data.first().copied(),
                    })
                }
            })
    }

    /// The one instruction across `txs` that is this action, in transactions
    /// that hold nothing else.
    fn sole<'t>(
        &self,
        txs: &'t [VersionedTransaction],
    ) -> Result<NamedInstruction<'t>, VerifyError> {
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
        return Err(VerifyError::ActionCount {
            action,
            found: found.len(),
        });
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
        return Err(VerifyError::ActionAccount {
            action,
            role,
            expected: *expected,
            actual,
        });
    }
    Ok(())
}

/// The decoded arguments of `ix`, under the single `args` parameter the HPL
/// IDLs declare.
fn args(ix: &NamedInstruction<'_>, action: &'static str) -> Result<serde_json::Value, VerifyError> {
    ix.args()
        .map(|args| args["args"].clone())
        .ok_or(VerifyError::ActionUnreadable { action })
}

/// The hotspot a request names, by its helium public key.
fn requested_hotspot(key: &str) -> Result<helium_crypto::PublicKey, VerifyError> {
    key.parse().map_err(|_| VerifyError::RequestUnreadable {
        field: "hotspot key",
    })
}

/// The id Bubblegum gives the asset at leaf `nonce` of `tree`.
fn bubblegum_asset_id(tree: &Pubkey, nonce: u64) -> Pubkey {
    let (id, _) = Pubkey::find_program_address(
        &[b"asset", tree.as_ref(), &nonce.to_le_bytes()],
        &KnownProgram::Bubblegum.id(),
    );
    id
}

/// Refuse unless the Bubblegum instruction `ix` acts on `asset`.
///
/// A Bubblegum instruction names its asset by a leaf: Bubblegum derives the
/// asset's id from the merkle tree and the leaf nonce the instruction carries,
/// and verifies the proof against a leaf hashed with that id. An instruction
/// whose tree and nonce do not derive to `asset` therefore cannot act on it,
/// and one that does cannot act on anything else. A tree loaded from a lookup
/// table cannot be read, and is refused.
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
        .ok_or(VerifyError::ActionUnreadable { action })?;
    let actual = bubblegum_asset_id(&tree, nonce);
    if actual != *asset {
        return Err(VerifyError::ActionAccount {
            action,
            role: "asset",
            expected: *asset,
            actual,
        });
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
    let ix = Action {
        name: ACTION,
        program: KnownProgram::Bubblegum,
        methods: ASSET_TRANSFER,
        setup: &[],
    }
    .sole(txs)?;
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
    let ix = Action {
        name: ACTION,
        program: KnownProgram::Bubblegum,
        methods: ASSET_BURN,
        setup: &[],
    }
    .sole(txs)?;
    account_is(&ix, LEAF_OWNER_INDEX, owner, ACTION, "owner")?;
    assert_leaf_asset(&ix, BURN_TREE_INDEX, asset, ACTION)
}

/// Refuse unless the transaction credits DC to `recipient`, paid for by
/// `owner`'s HNT.
///
/// DC is non-transferable once minted, so a substituted recipient is not
/// recoverable: the HNT burns either way and the credits land elsewhere for
/// good.
///
/// This holds the mint instruction only, not what the transactions carry beside
/// it: the mint can arrive with a separate validator-tip transaction, which
/// moves SOL to the tip account.
pub fn assert_dc_mint(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    recipient: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits mint";
    let ix = one(txs, KnownProgram::DataCredits, DC_MINT, ACTION)?;
    account_is(&ix, DC_RECIPIENT_INDEX, recipient, ACTION, "recipient")?;
    account_is(&ix, DC_MINT_OWNER_INDEX, owner, ACTION, "payer")
}

/// Refuse unless the transaction delegates `amount` DC to `router_key` on
/// `sub_dao`, and does nothing else.
///
/// The router key is an argument rather than an account, so a substituted one
/// resolves to a different escrow: the DC leaves the wallet and becomes
/// spendable by someone else's router, and nothing here reverses it.
pub fn assert_dc_delegate(
    txs: &[VersionedTransaction],
    sub_dao: &Pubkey,
    router_key: &str,
    amount: u64,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits delegation";
    let ix = Action {
        name: ACTION,
        program: KnownProgram::DataCredits,
        methods: DC_DELEGATE,
        setup: &[],
    }
    .sole(txs)?;
    account_is(&ix, DC_SUB_DAO_INDEX, sub_dao, ACTION, "sub-dao")?;
    let args = args(&ix, ACTION)?;
    let actual = args["router_key"]
        .as_str()
        .ok_or(VerifyError::ActionUnreadable { action: ACTION })?;
    if actual != router_key {
        return Err(VerifyError::ActionValue {
            action: ACTION,
            field: "router key",
            expected: router_key.to_string(),
            actual: actual.to_string(),
        });
    }
    assert_arg_amount(&args, amount, ACTION)
}

/// Refuse unless the transaction burns `amount` DC held by `owner`, and does
/// nothing else.
pub fn assert_dc_burn(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    amount: u64,
) -> Result<(), VerifyError> {
    const ACTION: &str = "data-credits burn";
    let ix = Action {
        name: ACTION,
        program: KnownProgram::DataCredits,
        methods: DC_BURN,
        setup: &[],
    }
    .sole(txs)?;
    account_is(&ix, DC_BURN_OWNER_INDEX, owner, ACTION, "holder")?;
    assert_arg_amount(&args(&ix, ACTION)?, amount, ACTION)
}

fn assert_arg_amount(
    args: &serde_json::Value,
    expected: u64,
    action: &'static str,
) -> Result<(), VerifyError> {
    let actual = args["amount"]
        .as_u64()
        .ok_or(VerifyError::ActionUnreadable { action })?;
    if actual != expected {
        return Err(VerifyError::ActionValue {
            action,
            field: "amount",
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

/// Refuse unless the transaction points a hotspot's rewards at `destination`,
/// on `owner`'s authority, and does nothing else but create the recipient
/// account that destination is kept on.
///
/// A substituted destination is the highest-value thing a builder can return:
/// unlike a one-off transfer it is a standing redirect that keeps paying after
/// the compromise is found, and undoing it needs a second on-chain action.
pub fn assert_rewards_destination(
    txs: &[VersionedTransaction],
    owner: &Pubkey,
    destination: &Pubkey,
) -> Result<(), VerifyError> {
    const ACTION: &str = "rewards-destination update";
    let ix = Action {
        name: ACTION,
        program: KnownProgram::LazyDistributor,
        methods: REWARDS_DESTINATION,
        setup: REWARDS_RECIPIENT_INIT,
    }
    .sole(txs)?;
    account_is(&ix, DESTINATION_INDEX, destination, ACTION, "destination")?;
    account_is(&ix, DESTINATION_OWNER_INDEX, owner, ACTION, "authority")?;
    // A recipient is created at the payer's expense, so one created for any
    // other hotspot is rent the caller did not ask to pay.
    let recipient = ix.account(DESTINATION_RECIPIENT_INDEX)?;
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
    let ix = Action {
        name: ACTION,
        program: KnownProgram::HeliumEntityManager,
        methods: HOTSPOT_ISSUE,
        setup: &[],
    }
    .sole(txs)?;
    account_is(
        &ix,
        ISSUE_KEY_TO_ASSET_INDEX,
        &Dao::Hnt.entity_key_to_kta_key(hotspot),
        ACTION,
        "key-to-asset",
    )?;
    account_is(&ix, ISSUE_RECIPIENT_INDEX, recipient, ACTION, "recipient")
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
    let ix = Action {
        name: ACTION,
        program: KnownProgram::HeliumEntityManager,
        methods: &[onboard_method(subdao)],
        setup: &[],
    }
    .sole(txs)?;
    account_is(
        &ix,
        HOTSPOT_INFO_INDEX,
        &subdao.info_key(&hotspot),
        ACTION,
        "hotspot info",
    )?;
    account_is(&ix, HOTSPOT_OWNER_INDEX, owner, ACTION, "owner")?;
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
    let ix = Action {
        name: ACTION,
        program: KnownProgram::HeliumEntityManager,
        methods: &[update_method(subdao)],
        setup: &[],
    }
    .sole(txs)?;
    account_is(
        &ix,
        HOTSPOT_INFO_INDEX,
        &subdao.info_key(&hotspot),
        ACTION,
        "hotspot info",
    )?;
    account_is(&ix, HOTSPOT_OWNER_INDEX, owner, ACTION, "owner")?;
    let args = args(&ix, ACTION)?;
    let (lat, lon) = request
        .location
        .map(|LatLng { lat, lng }| (Some(lat), Some(lng)))
        .unwrap_or_default();
    assert_asserted_location(&args, lat, lon, ACTION)?;
    for (field, requested) in [
        ("gain", request.gain.is_some()),
        ("elevation", request.elevation.is_some()),
    ] {
        if !requested && !args[field].is_null() {
            return Err(VerifyError::ActionUnrequested {
                action: ACTION,
                field,
            });
        }
    }
    Ok(())
}

fn assert_asserted_location(
    args: &serde_json::Value,
    lat: Option<f64>,
    lon: Option<f64>,
    action: &'static str,
) -> Result<(), VerifyError> {
    let expected = hotspot::cell_for(lat, lon)
        .map_err(|_| VerifyError::ActionUnreadable { action })?
        .map(u64::from);
    let actual = args["location"].as_u64();
    if actual != expected {
        return Err(VerifyError::ActionValue {
            action,
            field: "location",
            expected: format!("{expected:?}"),
            actual: format!("{actual:?}"),
        });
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
    Err(VerifyError::ActionNotWrapped { action })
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
    use super::{super::JUPITER_AGGREGATOR_V6, *};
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
    const D_ONBOARD_IOT: [u8; 8] = [98, 179, 127, 51, 58, 191, 174, 188];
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

    /// `tx`, with `extra` after the action's own instruction.
    fn with(t: &VersionedTransaction, extra: Instruction) -> VersionedTransaction {
        let VersionedMessage::Legacy(msg) = &t.message else {
            panic!("the fixtures build legacy messages");
        };
        let payer = msg.account_keys[0];
        let mut ixs: Vec<Instruction> = msg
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
        ixs.push(extra);
        txn(payer, &ixs)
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
        let onboard = onboard_request(w, HOTSPOT, Some(LAT), Some(LON));
        let update = update_request(w, HOTSPOT, Some((LAT, LON)), None, None);
        let info = SubDao::Iot.info_key(&hotspot(HOTSPOT));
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
                destination_tx(w, w),
                Box::new(|txs| assert_rewards_destination(txs, &w, &w)),
            ),
            (
                "hotspot issue",
                issue_tx(&hotspot(HOTSPOT), w),
                Box::new(|txs| assert_hotspot_issue(txs, &hotspot(HOTSPOT), &w)),
            ),
            (
                "hotspot onboard",
                onboard_tx(info, w, Some(cell(LAT, LON))),
                Box::new(|txs| assert_hotspot_onboard(txs, &w, &onboard)),
            ),
            (
                "hotspot update",
                update_tx(info, w, Some(cell(LAT, LON)), None, None),
                Box::new(|txs| assert_hotspot_update(txs, &w, &update)),
            ),
        ];
        for (name, built, check) in checks {
            check(std::slice::from_ref(&built))
                .unwrap_or_else(|err| panic!("{name}: the action alone must pass: {err}"));
            let drained = with(&built, sol_transfer(w, 1_000_000_000));
            let err = check(std::slice::from_ref(&drained))
                .expect_err("a SOL transfer beside the action must be refused");
            assert!(
                matches!(err, VerifyError::UnexpectedProgram { program } if program == KnownProgram::SystemProgram.id()),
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
    fn another_method_of_the_same_program_beside_the_action_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let burn = ix(
            KnownProgram::Bubblegum,
            D_ASSET_BURN,
            &[],
            &[Pubkey::new_unique(), t.owner, t.owner],
        );
        let err = assert_asset_transfer(&[with(&t.tx(), burn)], &t.asset(), &t.owner, &t.recipient)
            .expect_err("a burn beside a transfer must be refused");
        assert!(
            matches!(
                err,
                VerifyError::UnexpectedInstruction { tag: Some(116), .. }
            ),
            "{err}"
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
        let err = assert_asset_transfer(
            &[with(&t.tx(), unnamed)],
            &t.asset(),
            &t.owner,
            &t.recipient,
        )
        .expect_err("an unnamed instruction must be refused");
        assert!(
            matches!(err, VerifyError::UnexpectedInstruction { tag: Some(1), .. }),
            "{err}"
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
            bubblegum_asset_id(&self.tree, self.nonce)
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
        let asset: Pubkey = "CHkA18nw3Ahw49qktAaURGhuWyZnRZsTWsHjHFt2NMqa"
            .parse()
            .expect("an asset address");
        assert_eq!(bubblegum_asset_id(&tree, 141_495), asset);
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
        let err = assert_asset_transfer(&[t.tx()], &t.asset(), &t.owner, &Pubkey::new_unique())
            .expect_err("a substituted recipient must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "recipient",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_asset_transfer_of_someone_elses_asset_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_asset_transfer(&[t.tx()], &t.asset(), &Pubkey::new_unique(), &t.recipient)
            .expect_err("another owner's asset must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "current owner",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_asset_transfer_of_another_asset_of_the_owner_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let requested = t.asset();
        let moved = Transfer { nonce: 43, ..t };
        let err = assert_asset_transfer(&[moved.tx()], &requested, &moved.owner, &moved.recipient)
            .expect_err("another leaf must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "asset", .. }),
            "{err}"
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
        let err = assert_asset_transfer(&[moved.tx()], &requested, &moved.owner, &moved.recipient)
            .expect_err("a leaf of another tree must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "asset", .. }),
            "{err}"
        );
    }

    #[test]
    fn an_asset_transfer_whose_tree_is_loaded_from_a_lookup_table_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let mut built = t.tx();
        if let VersionedMessage::Legacy(msg) = &mut built.message {
            msg.instructions[0].accounts[TRANSFER_TREE_INDEX] = 99;
        }
        let err = assert_asset_transfer(&[built], &t.asset(), &t.owner, &t.recipient)
            .expect_err("an unreadable tree must be refused");
        assert!(matches!(err, VerifyError::LookupTable { .. }), "{err}");
    }

    #[test]
    fn an_asset_transfer_whose_leaf_cannot_be_read_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let mut a = vec![Pubkey::new_unique(), t.owner, t.owner, t.recipient, t.tree];
        a.extend(filler(3));
        let built = tx(KnownProgram::Bubblegum, D_ASSET_TRANSFER, &[0, 1, 2], &a);
        let err = assert_asset_transfer(&[built], &t.asset(), &t.owner, &t.recipient)
            .expect_err("an unreadable leaf must be refused");
        assert!(matches!(err, VerifyError::ActionUnreadable { .. }), "{err}");
    }

    #[test]
    fn no_asset_transfer_at_all_is_refused() {
        let (w, r) = (Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_asset_transfer(&[], &Pubkey::new_unique(), &w, &r)
            .expect_err("nothing built must be refused");
        assert!(
            matches!(err, VerifyError::ActionCount { found: 0, .. }),
            "{err}"
        );
    }

    #[test]
    fn a_second_asset_transfer_is_refused() {
        let t = Transfer::new(Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_asset_transfer(&[t.tx(), t.tx()], &t.asset(), &t.owner, &t.recipient)
            .expect_err("a batch must be refused");
        assert!(
            matches!(err, VerifyError::ActionCount { found: 2, .. }),
            "{err}"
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
        let err = wrapped::asset_transfer(&[t.tx()]).expect_err("a proposal must wrap it");
        assert!(matches!(err, VerifyError::ActionNotWrapped { .. }), "{err}");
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
            bubblegum_asset_id(&self.tree, self.nonce)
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
        let err = assert_asset_burn(&[b.tx()], &b.asset(), &Pubkey::new_unique())
            .expect_err("another owner's asset must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "owner", .. }),
            "{err}"
        );
    }

    #[test]
    fn an_asset_burn_of_another_asset_of_the_owner_is_refused() {
        let b = Burn::new(Pubkey::new_unique());
        let requested = b.asset();
        let other = Burn { nonce: 8, ..b };
        let err = assert_asset_burn(&[other.tx()], &requested, &other.owner)
            .expect_err("another leaf must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "asset", .. }),
            "{err}"
        );
    }

    #[test]
    fn a_batch_burning_two_assets_is_refused() {
        let b = Burn::new(Pubkey::new_unique());
        let err = assert_asset_burn(&[b.tx(), b.tx()], &b.asset(), &b.owner)
            .expect_err("a batch must be refused");
        assert!(
            matches!(err, VerifyError::ActionCount { found: 2, .. }),
            "{err}"
        );
    }

    #[test]
    fn a_proposal_carrying_an_asset_burn_is_refused() {
        let err = wrapped::asset_burn(&[Burn::new(Pubkey::new_unique()).tx()])
            .expect_err("a proposal must wrap it");
        assert!(matches!(err, VerifyError::ActionNotWrapped { .. }), "{err}");
    }

    // --- dc mint --------------------------------------------------------

    fn dc_mint_tx(recipient: Pubkey, owner: Pubkey) -> VersionedTransaction {
        let mut a = filler(4);
        a.push(recipient);
        a.push(owner);
        a.extend(filler(2));
        tx(KnownProgram::DataCredits, D_DC_MINT, &[], &a)
    }

    #[test]
    fn a_dc_mint_to_the_requested_payee_is_accepted() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_dc_mint(&[dc_mint_tx(p, w)], &w, &p).expect("the requested mint");
    }

    #[test]
    fn a_dc_mint_credited_elsewhere_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_dc_mint(&[dc_mint_tx(Pubkey::new_unique(), w)], &w, &p)
            .expect_err("a substituted payee must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "recipient",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_dc_mint_paid_by_another_wallet_is_refused() {
        let (w, p) = (Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_dc_mint(&[dc_mint_tx(p, Pubkey::new_unique())], &w, &p)
            .expect_err("another payer must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "payer", .. }),
            "{err}"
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
    fn a_delegation_to_another_router_is_refused() {
        let sd = Pubkey::new_unique();
        let err = assert_dc_delegate(&[dc_delegate_tx(sd, HOTSPOT, 500)], &sd, ROUTER, 500)
            .expect_err("a substituted router must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "router key",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_delegation_of_another_amount_is_refused() {
        let sd = Pubkey::new_unique();
        let err = assert_dc_delegate(&[dc_delegate_tx(sd, ROUTER, 999)], &sd, ROUTER, 500)
            .expect_err("a substituted amount must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "amount",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_delegation_to_another_subdao_is_refused() {
        let err = assert_dc_delegate(
            &[dc_delegate_tx(Pubkey::new_unique(), ROUTER, 500)],
            &Pubkey::new_unique(),
            ROUTER,
            500,
        )
        .expect_err("a substituted sub-dao must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "sub-dao",
                    ..
                }
            ),
            "{err}"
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
        let err = assert_dc_delegate(&[t], &sd, ROUTER, 500)
            .expect_err("an undecodable delegation must be refused");
        assert!(matches!(err, VerifyError::ActionUnreadable { .. }), "{err}");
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
        let err = assert_dc_burn(&[dc_burn_tx(w, 9_999)], &w, 1_000)
            .expect_err("a substituted amount must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "amount",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_dc_burn_of_another_wallets_credits_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_dc_burn(&[dc_burn_tx(Pubkey::new_unique(), 1_000)], &w, 1_000)
            .expect_err("another holder must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "holder", .. }),
            "{err}"
        );
    }

    #[test]
    fn a_proposal_carrying_a_dc_burn_or_delegation_is_refused() {
        let w = Pubkey::new_unique();
        assert!(wrapped::dc_burn(&[dc_burn_tx(w, 1)]).is_err());
        assert!(wrapped::dc_delegate(&[dc_delegate_tx(w, ROUTER, 1)]).is_err());
    }

    // --- rewards destination --------------------------------------------

    /// An update naming `owner` and `destination`, on a recipient account that
    /// is fixed per test so an initialization can name the same one.
    fn destination_ix(recipient: Pubkey, owner: Pubkey, destination: Pubkey) -> Instruction {
        ix(
            KnownProgram::LazyDistributor,
            D_UPDATE_DESTINATION,
            &[],
            &[recipient, owner, destination],
        )
    }

    fn destination_tx(owner: Pubkey, destination: Pubkey) -> VersionedTransaction {
        txn(
            owner,
            &[destination_ix(Pubkey::new_unique(), owner, destination)],
        )
    }

    fn init_recipient_ix(payer: Pubkey, recipient: Pubkey) -> Instruction {
        let mut a = vec![payer, Pubkey::new_unique(), recipient];
        a.extend(filler(3));
        ix(KnownProgram::LazyDistributor, D_INIT_RECIPIENT, &[], &a)
    }

    #[test]
    fn the_requested_rewards_destination_is_accepted() {
        let (w, d) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_rewards_destination(&[destination_tx(w, d)], &w, &d)
            .expect("the requested redirect");
    }

    #[test]
    fn a_rewards_destination_creating_its_own_recipient_is_accepted() {
        let (w, d, r) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = txn(w, &[init_recipient_ix(w, r), destination_ix(r, w, d)]);
        assert_rewards_destination(&[built], &w, &d).expect("the recipient the update needs");
    }

    #[test]
    fn a_rewards_destination_creating_another_recipient_is_refused() {
        let (w, d, r) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let built = txn(
            w,
            &[
                init_recipient_ix(w, Pubkey::new_unique()),
                destination_ix(r, w, d),
            ],
        );
        let err = assert_rewards_destination(&[built], &w, &d)
            .expect_err("rent for another hotspot's recipient must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "initialized recipient",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_redirected_rewards_destination_is_refused() {
        let (w, d) = (Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_rewards_destination(&[destination_tx(w, Pubkey::new_unique())], &w, &d)
            .expect_err("a substituted destination must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "destination",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn a_rewards_redirect_authorized_by_another_wallet_is_refused() {
        let (w, d) = (Pubkey::new_unique(), Pubkey::new_unique());
        let err = assert_rewards_destination(&[destination_tx(Pubkey::new_unique(), d)], &w, &d)
            .expect_err("another authority must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "authority",
                    ..
                }
            ),
            "{err}"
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
        let err = assert_hotspot_issue(&[issue_tx(&h, Pubkey::new_unique())], &h, &w)
            .expect_err("a substituted recipient must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "recipient",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn another_hotspot_issued_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_issue(
            &[issue_tx(&hotspot(OTHER_HOTSPOT), w)],
            &hotspot(HOTSPOT),
            &w,
        )
        .expect_err("another hotspot must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "key-to-asset",
                    ..
                }
            ),
            "{err}"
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

    #[test]
    fn an_onboard_at_the_asserted_location_is_accepted() {
        let w = Pubkey::new_unique();
        assert_hotspot_onboard(
            &[onboard_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)))],
            &w,
            &onboard_request(w, HOTSPOT, Some(LAT), Some(LON)),
        )
        .expect("the asserted location");
    }

    #[test]
    fn an_onboard_at_another_location_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_onboard(
            &[onboard_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(51.5074, -0.1278)),
            )],
            &w,
            &onboard_request(w, HOTSPOT, Some(LAT), Some(LON)),
        )
        .expect_err("a substituted location must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "location",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_onboard_for_another_owner_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_onboard(
            &[onboard_tx(
                iot_info(HOTSPOT),
                Pubkey::new_unique(),
                Some(cell(LAT, LON)),
            )],
            &w,
            &onboard_request(w, HOTSPOT, Some(LAT), Some(LON)),
        )
        .expect_err("another owner must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "owner", .. }),
            "{err}"
        );
    }

    #[test]
    fn an_onboard_of_another_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_onboard(
            &[onboard_tx(iot_info(OTHER_HOTSPOT), w, Some(cell(LAT, LON)))],
            &w,
            &onboard_request(w, HOTSPOT, Some(LAT), Some(LON)),
        )
        .expect_err("another hotspot must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "hotspot info",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_onboard_to_another_network_is_refused() {
        let w = Pubkey::new_unique();
        let mobile = OnboardDataOnlyHotspotRequest {
            network: DataOnlyNetwork::Mobile,
            ..onboard_request(w, HOTSPOT, Some(LAT), Some(LON))
        };
        let err = assert_hotspot_onboard(
            &[onboard_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)))],
            &w,
            &mobile,
        )
        .expect_err("an IoT onboard for a Mobile request must be refused");
        assert!(
            matches!(err, VerifyError::UnexpectedInstruction { .. }),
            "{err}"
        );
    }

    #[test]
    fn an_onboard_request_naming_no_readable_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_onboard(
            &[onboard_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)))],
            &w,
            &onboard_request(w, "not-a-key", Some(LAT), Some(LON)),
        )
        .expect_err("an unreadable hotspot must be refused");
        assert!(
            matches!(err, VerifyError::RequestUnreadable { .. }),
            "{err}"
        );
    }

    #[test]
    fn an_onboard_asserting_an_unrequested_location_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_onboard(
            &[onboard_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)))],
            &w,
            &onboard_request(w, HOTSPOT, None, None),
        )
        .expect_err("an unrequested assertion must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "location",
                    ..
                }
            ),
            "{err}"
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

    #[test]
    fn the_requested_hotspot_update_is_accepted() {
        let w = Pubkey::new_unique();
        assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                None,
                None,
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect("the requested assertion");
    }

    #[test]
    fn an_update_at_another_location_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(51.5074, -0.1278)),
                None,
                None,
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect_err("a substituted location must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionValue {
                    field: "location",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_update_setting_a_gain_that_was_not_requested_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                None,
                Some(30),
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect_err("an unrequested gain must be refused");
        assert!(
            matches!(err, VerifyError::ActionUnrequested { field: "gain", .. }),
            "{err}"
        );
    }

    #[test]
    fn an_update_setting_an_elevation_that_was_not_requested_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                Some(10),
                None,
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), Some(3.0), None),
        )
        .expect_err("an unrequested elevation must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionUnrequested {
                    field: "elevation",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_update_setting_a_gain_that_was_requested_is_accepted() {
        // The value is the service's to convert; only its presence is checked.
        let w = Pubkey::new_unique();
        assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                None,
                Some(30),
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), Some(3.0), None),
        )
        .expect("a requested gain");
    }

    #[test]
    fn an_update_for_another_owner_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                Pubkey::new_unique(),
                Some(cell(LAT, LON)),
                None,
                None,
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect_err("another owner must be refused");
        assert!(
            matches!(err, VerifyError::ActionAccount { role: "owner", .. }),
            "{err}"
        );
    }

    #[test]
    fn an_update_of_another_hotspot_is_refused() {
        let w = Pubkey::new_unique();
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(OTHER_HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                None,
                None,
            )],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect_err("another hotspot must be refused");
        assert!(
            matches!(
                err,
                VerifyError::ActionAccount {
                    role: "hotspot info",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn an_update_on_another_network_is_refused() {
        let w = Pubkey::new_unique();
        let mobile = UpdateInfoRequest {
            device_type: DeviceType::Mobile,
            ..update_request(w, HOTSPOT, Some((LAT, LON)), None, None)
        };
        let err = assert_hotspot_update(
            &[update_tx(
                iot_info(HOTSPOT),
                w,
                Some(cell(LAT, LON)),
                None,
                None,
            )],
            &w,
            &mobile,
        )
        .expect_err("an IoT update for a Mobile request must be refused");
        assert!(
            matches!(err, VerifyError::UnexpectedInstruction { .. }),
            "{err}"
        );
    }

    #[test]
    fn a_second_update_is_refused() {
        let w = Pubkey::new_unique();
        let t = update_tx(iot_info(HOTSPOT), w, Some(cell(LAT, LON)), None, None);
        let err = assert_hotspot_update(
            &[t.clone(), t],
            &w,
            &update_request(w, HOTSPOT, Some((LAT, LON)), None, None),
        )
        .expect_err("a batch must be refused");
        assert!(
            matches!(err, VerifyError::ActionCount { found: 2, .. }),
            "{err}"
        );
    }
}
