//! Reading the accounts a transaction loads from address lookup tables.
//!
//! A v0 message names a loaded account by its position in a table, so the
//! checks in [`super`] cannot tell which account it is from the transaction
//! alone. [`with_loaded_accounts`] reads the tables from the caller's own RPC
//! node, not from the service that built the transaction, and puts the loaded
//! accounts where the checks read them.
//!
//! A table's entries can be added to but not changed, and a closed table's
//! address cannot be used again, so an entry read at finalized commitment is
//! the one the transaction loads if it lands.

use super::{instruction_program, LookupTableError, ReadError, VerifyError};
use crate::{
    client::{SolanaRpcClient, MAX_ACCOUNTS_PER_REQUEST},
    keypair::Pubkey,
    solana_sdk::{
        account::Account,
        message::{
            v0::{LoadedAddresses, MessageAddressTableLookup},
            VersionedMessage,
        },
        transaction::VersionedTransaction,
    },
    Error,
};
use futures::{stream, StreamExt, TryStreamExt};
use itertools::Itertools;
use solana_address_lookup_table_interface::{
    program as address_lookup_table, state::AddressLookupTable,
};
use std::collections::HashMap;

/// Copies of `txs` for the checks in [`super`] to read, with every account
/// loaded from a lookup table among the static keys.
///
/// The copies are for checking only: they carry no signatures, and their
/// headers do not say which loaded accounts are writable. Sign the
/// transactions they were made from.
///
/// Tables are read at the client's commitment. Use a finalized one: a table
/// read below it can differ from the one the transaction loads.
///
/// Fails when a table cannot be read, or when a transaction invokes a program
/// loaded from one, which the runtime does not allow. Transactions that name no
/// table need no request.
pub async fn with_loaded_accounts<C: AsRef<SolanaRpcClient>>(
    client: &C,
    txs: &[VersionedTransaction],
) -> Result<Vec<VersionedTransaction>, Error> {
    let addresses: Vec<Pubkey> = txs
        .iter()
        .flat_map(|tx| tx.message.address_table_lookups().unwrap_or_default())
        .map(|lookup| lookup.account_key)
        .unique()
        .collect();
    let accounts = stream::iter(addresses.clone())
        .chunks(MAX_ACCOUNTS_PER_REQUEST)
        .map(|chunk| async move { client.as_ref().get_multiple_accounts(&chunk).await })
        .buffered(5)
        .try_collect::<Vec<_>>()
        .await?;
    let tables = addresses
        .into_iter()
        .zip(accounts.into_iter().flatten())
        .filter_map(|(address, account)| Some((address, account?)))
        .collect();
    txs.iter()
        .map(|tx| load_accounts(tx, &tables).map_err(Error::from))
        .collect()
}

/// A copy of `tx` with the accounts it loads from `tables` appended to its
/// static keys, in the order its instructions index them.
pub(super) fn load_accounts(
    tx: &VersionedTransaction,
    tables: &HashMap<Pubkey, Account>,
) -> Result<VersionedTransaction, VerifyError> {
    // Appending the loaded keys would make a loaded program readable, so it is
    // refused while the static keys are still told apart.
    tx.message
        .instructions()
        .iter()
        .try_for_each(|ix| instruction_program(tx, ix).map(drop))?;

    let lookups = tx.message.address_table_lookups().unwrap_or_default();
    let loaded = loaded_addresses(
        &tx.message,
        lookups.iter().map(|lookup| tables.get(&lookup.account_key)),
    )
    .map_err(|(table, source)| ReadError::LookupTable { table, source })?;

    let mut message = tx.message.clone();
    if let VersionedMessage::V0(v0) = &mut message {
        v0.account_keys.extend(loaded.writable);
        v0.account_keys.extend(loaded.readonly);
        v0.address_table_lookups.clear();
    }
    Ok(VersionedTransaction {
        signatures: vec![],
        message,
    })
}

/// The accounts `message` loads, read from `tables`, the accounts fetched for
/// its lookups in lookup order. Instructions index the writable ones, then the
/// readonly ones, after the static keys.
///
/// Fails with the address of a table that does not give every account the
/// message loads from it, and why: a guess would misalign every index after
/// it.
pub(super) fn loaded_addresses<'a>(
    message: &VersionedMessage,
    tables: impl IntoIterator<Item = Option<&'a Account>>,
) -> Result<LoadedAddresses, (Pubkey, LookupTableError)> {
    let mut tables = tables.into_iter();
    message
        .address_table_lookups()
        .unwrap_or_default()
        .iter()
        .map(|lookup| {
            loaded_from(lookup, tables.next().flatten()).map_err(|err| (lookup.account_key, err))
        })
        .collect()
}

/// The accounts `lookup` loads from `account`, the one at its table's address.
fn loaded_from(
    lookup: &MessageAddressTableLookup,
    account: Option<&Account>,
) -> Result<LoadedAddresses, LookupTableError> {
    let account = account.ok_or(LookupTableError::Missing)?;
    if account.owner != address_lookup_table::ID {
        return Err(LookupTableError::WrongOwner {
            owner: account.owner,
        });
    }
    let table =
        AddressLookupTable::deserialize(&account.data).map_err(LookupTableError::Undecodable)?;
    let entries = |positions: &[u8]| {
        positions
            .iter()
            .map(|&position| {
                table
                    .addresses
                    .get(usize::from(position))
                    .copied()
                    .ok_or(LookupTableError::NoEntry { position })
            })
            .collect::<Result<Vec<_>, _>>()
    };
    Ok(LoadedAddresses {
        writable: entries(&lookup.writable_indexes)?,
        readonly: entries(&lookup.readonly_indexes)?,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::solana_sdk::{
        instruction::{AccountMeta, CompiledInstruction, Instruction},
        message::{v0, AddressLookupTableAccount},
    };
    use crate::{
        b64,
        solana_client::{
            client_error,
            rpc_client::RpcClientConfig,
            rpc_request::{RpcError, RpcRequest},
            rpc_sender::{RpcSender, RpcTransportStats},
        },
        verify::{instruction_account, InvocationError},
    };
    use serde_json::{json, Value};
    use solana_address_lookup_table_interface::state::LookupTableMeta;
    use std::{borrow::Cow, slice, sync::Arc};

    /// The on-chain account of a lookup table holding `addresses`.
    pub(in crate::verify) fn table_account(addresses: Vec<Pubkey>) -> Account {
        Account {
            lamports: 1,
            data: AddressLookupTable {
                meta: LookupTableMeta::default(),
                addresses: Cow::Owned(addresses),
            }
            .serialize_for_tests()
            .expect("serialize lookup table"),
            owner: address_lookup_table::ID,
            executable: false,
            rent_epoch: u64::MAX,
        }
    }

    /// `ixs` compiled against one table holding `addresses`, as the
    /// blockchain-api compiles them, and that table.
    pub(in crate::verify) fn compiled_with_table(
        payer: &Pubkey,
        ixs: &[Instruction],
        addresses: Vec<Pubkey>,
    ) -> (VersionedTransaction, HashMap<Pubkey, Account>) {
        let table = AddressLookupTableAccount {
            key: Pubkey::new_unique(),
            addresses: addresses.clone(),
        };
        let tables = HashMap::from([(table.key, table_account(addresses))]);
        let message = v0::Message::try_compile(payer, ixs, &[table], Default::default())
            .expect("compile the fixture");
        let tx = VersionedTransaction {
            signatures: vec![],
            message: VersionedMessage::V0(message),
        };
        (tx, tables)
    }

    /// An instruction naming a static, a readonly loaded and a writable loaded
    /// account, in that order, and the table it is compiled against.
    fn mixed() -> ([Pubkey; 3], VersionedTransaction, HashMap<Pubkey, Account>) {
        let keys = [(); 3].map(|_| Pubkey::new_unique());
        let ix = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![
                AccountMeta::new(keys[0], false),
                AccountMeta::new_readonly(keys[1], false),
                AccountMeta::new(keys[2], false),
            ],
            data: vec![],
        };
        let (tx, tables) = compiled_with_table(
            &Pubkey::new_unique(),
            &[ix],
            vec![Pubkey::new_unique(), keys[1], keys[2]],
        );
        let lookup = &tx.message.address_table_lookups().expect("a v0 message")[0];
        assert_eq!(
            (&lookup.writable_indexes, &lookup.readonly_indexes),
            (&vec![2], &vec![1]),
            "the fixture loads one account of each kind"
        );
        (keys, tx, tables)
    }

    /// The table `tx` is refused for, and why.
    fn unresolved(
        tx: &VersionedTransaction,
        tables: &HashMap<Pubkey, Account>,
    ) -> (Pubkey, LookupTableError) {
        match load_accounts(tx, tables).expect_err("the table must be refused") {
            VerifyError::Read(ReadError::LookupTable { table, source }) => (table, source),
            other => panic!("refused for another reason: {other}"),
        }
    }

    #[test]
    fn loaded_accounts_are_read_at_the_positions_instructions_name() {
        let (keys, tx, tables) = mixed();
        let loaded = load_accounts(&tx, &tables).expect("a readable table");
        let ix = &loaded.message.instructions()[0];
        for (slot, key) in keys.iter().enumerate() {
            assert_eq!(
                instruction_account(&loaded, ix, slot).expect("a readable account"),
                *key,
                "account {slot}"
            );
        }
    }

    #[test]
    fn writable_accounts_of_every_table_come_before_readonly_ones() {
        let keys = [(); 4].map(|_| Pubkey::new_unique());
        let lookups = [(); 2].map(|_| MessageAddressTableLookup {
            account_key: Pubkey::new_unique(),
            writable_indexes: vec![1],
            readonly_indexes: vec![0],
        });
        let tables = [
            table_account(vec![keys[2], keys[0]]),
            table_account(vec![keys[3], keys[1]]),
        ];
        let message = VersionedMessage::V0(v0::Message {
            address_table_lookups: lookups.to_vec(),
            ..Default::default()
        });
        let loaded =
            loaded_addresses(&message, tables.iter().map(Some)).expect("two readable tables");
        assert_eq!(loaded.writable, keys[..2]);
        assert_eq!(loaded.readonly, keys[2..]);
    }

    #[test]
    fn a_missing_table_is_refused() {
        let (_, tx, tables) = mixed();
        let named = *tables.keys().next().expect("one table");
        let (table, why) = unresolved(&tx, &HashMap::new());
        assert_eq!(table, named);
        assert!(matches!(why, LookupTableError::Missing), "{why}");
    }

    #[test]
    fn a_table_owned_by_another_program_is_refused() {
        let (_, tx, mut tables) = mixed();
        let (named, account) = tables.iter_mut().next().expect("one table");
        let named = *named;
        let other = Pubkey::new_unique();
        account.owner = other;
        let (table, why) = unresolved(&tx, &tables);
        assert_eq!(table, named);
        assert!(
            matches!(why, LookupTableError::WrongOwner { owner } if owner == other),
            "{why}"
        );
    }

    #[test]
    fn a_table_that_does_not_decode_is_refused() {
        let (_, tx, mut tables) = mixed();
        let (named, account) = tables.iter_mut().next().expect("one table");
        let named = *named;
        account.data.clear();
        let (table, why) = unresolved(&tx, &tables);
        assert_eq!(table, named);
        assert!(matches!(why, LookupTableError::Undecodable(_)), "{why}");
    }

    #[test]
    fn a_table_too_short_for_an_index_is_refused() {
        let (keys, tx, mut tables) = mixed();
        let (named, account) = tables.iter_mut().next().expect("one table");
        let named = *named;
        // Holds the readonly entry at 1 but not the writable one at 2.
        *account = table_account(vec![Pubkey::new_unique(), keys[1]]);
        let (table, why) = unresolved(&tx, &tables);
        assert_eq!(table, named);
        assert!(
            matches!(why, LookupTableError::NoEntry { position: 2 }),
            "{why}"
        );
    }

    #[test]
    fn a_program_loaded_from_a_table_is_refused() {
        // The table resolves, so only the program check can refuse this.
        let (_, mut tx, tables) = mixed();
        let loaded_index = tx.message.static_account_keys().len() as u8;
        if let VersionedMessage::V0(message) = &mut tx.message {
            message.instructions.push(CompiledInstruction {
                program_id_index: loaded_index,
                accounts: vec![],
                data: vec![],
            });
        }
        let err = load_accounts(&tx, &tables).expect_err("a loaded program must be refused");
        assert!(
            matches!(
                err,
                VerifyError::Invocation(InvocationError::NotListed { what: "a program" })
            ),
            "{err}"
        );
    }

    /// `account` as a node returns it.
    fn rpc_account(account: &Account) -> Value {
        json!({
            "lamports": account.lamports,
            "data": [b64::encode(&account.data), "base64"],
            "owner": account.owner.to_string(),
            "executable": account.executable,
            "rentEpoch": account.rent_epoch,
        })
    }

    /// A client whose node answers a request for several accounts with
    /// `accounts`, in order.
    fn answering(accounts: &[Option<&Account>]) -> Arc<SolanaRpcClient> {
        let value: Vec<_> = accounts
            .iter()
            .map(|account| account.map(rpc_account))
            .collect();
        let answer = json!({ "context": { "slot": 1 }, "value": value });
        Arc::new(SolanaRpcClient::new_mock_with_mocks(
            "succeeds".to_string(),
            HashMap::from([(RpcRequest::GetMultipleAccounts, answer)]),
        ))
    }

    #[tokio::test]
    async fn each_transaction_is_read_with_the_table_it_names() {
        let ((first, tx_a, tables_a), (second, tx_b, tables_b)) = (mixed(), mixed());
        let accounts = [&tables_a, &tables_b].map(|tables| tables.values().next());
        let read = with_loaded_accounts(&answering(&accounts), &[tx_a, tx_b])
            .await
            .expect("two readable tables");
        for (tx, keys) in read.iter().zip([first, second]) {
            let ix = &tx.message.instructions()[0];
            let named = [0, 1, 2].map(|slot| instruction_account(tx, ix, slot).expect("account"));
            assert_eq!(named, keys);
        }
    }

    #[tokio::test]
    async fn a_table_the_node_does_not_hold_is_refused() {
        // The absent table is the first of two, so an answer that is not
        // matched to its address blames the other.
        let ((_, tx_a, tables_a), (_, tx_b, tables_b)) = (mixed(), mixed());
        let absent = *tables_a.keys().next().expect("one table");
        let client = answering(&[None, tables_b.values().next()]);
        let err = with_loaded_accounts(&client, &[tx_a, tx_b])
            .await
            .expect_err("an absent table must be refused");
        assert!(
            matches!(
                err,
                Error::Verify(VerifyError::Read(ReadError::LookupTable { table, source: LookupTableError::Missing })) if table == absent
            ),
            "{err}"
        );
    }

    /// An RPC transport that answers each key asked for with its account in
    /// `accounts`, and refuses a request for more keys than a node allows.
    struct LimitedSender {
        accounts: HashMap<Pubkey, Account>,
    }

    #[async_trait::async_trait]
    impl RpcSender for LimitedSender {
        async fn send(&self, _: RpcRequest, params: Value) -> client_error::Result<Value> {
            let keys: Vec<String> =
                serde_json::from_value(params[0].clone()).expect("a list of keys");
            if keys.len() > 100 {
                return Err(RpcError::ForUser("too many inputs".to_string()).into());
            }
            let value: Vec<_> = keys
                .iter()
                .map(|key| self.accounts.get(&key.parse().expect("a key")))
                .map(|account| account.map(rpc_account))
                .collect();
            Ok(json!({ "context": { "slot": 1 }, "value": value }))
        }

        fn get_transport_stats(&self) -> RpcTransportStats {
            Default::default()
        }

        fn url(&self) -> String {
            "limited".to_string()
        }
    }

    #[tokio::test]
    async fn more_tables_than_one_request_allows_are_each_read_at_their_address() {
        let (expected, fixtures): (Vec<_>, Vec<_>) = (0..=MAX_ACCOUNTS_PER_REQUEST)
            .map(|_| mixed())
            .map(|(keys, tx, tables)| (keys, (tx, tables)))
            .unzip();
        let (txs, tables): (Vec<_>, Vec<_>) = fixtures.into_iter().unzip();
        let client = Arc::new(SolanaRpcClient::new_sender(
            LimitedSender {
                accounts: tables.into_iter().flatten().collect(),
            },
            RpcClientConfig::default(),
        ));
        let read = with_loaded_accounts(&client, &txs)
            .await
            .expect("every table is read");
        let named: Vec<_> = read
            .iter()
            .map(|tx| {
                let ix = &tx.message.instructions()[0];
                [0, 1, 2].map(|slot| instruction_account(tx, ix, slot).expect("account"))
            })
            .collect();
        assert_eq!(named, expected);
    }

    #[test]
    fn an_account_an_instruction_does_not_name_is_not_blamed_on_a_table() {
        let (_, tx, tables) = mixed();
        let read = load_accounts(&tx, &tables).expect("a readable table");
        let ix = &read.message.instructions()[0];
        let err = instruction_account(&read, ix, ix.accounts.len())
            .expect_err("a position past the instruction's accounts");
        assert!(
            matches!(err, VerifyError::Read(ReadError::Field { .. })),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_transaction_naming_no_table_needs_no_request() {
        // The "fails" mock answers every request with an error.
        let client = Arc::new(SolanaRpcClient::new_mock("fails".to_string()));
        let (_, with_table, _) = mixed();
        with_loaded_accounts(&client, slice::from_ref(&with_table))
            .await
            .expect_err("a table has to be requested");

        let mut without = with_table;
        if let VersionedMessage::V0(message) = &mut without.message {
            message.address_table_lookups.clear();
        }
        let read = with_loaded_accounts(&client, slice::from_ref(&without))
            .await
            .expect("nothing to request");
        assert_eq!(read[0].message, without.message);
    }
}
