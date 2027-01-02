use anyhow::Result;
use std::io::Cursor;

use orchard::{
    keys::{FullViewingKey, IncomingViewingKey, PreparedIncomingViewingKey, Scope},
    note_encryption::{IronwoodDomain, OrchardDomain},
};
use zcash_address::unified::{Container, Encoding, Fvk, Ivk, Revision, Ufvk, Uitem, Uivk};
use zcash_note_encryption::try_note_decryption;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::{BranchId, NetworkType};

/// Accept payments within 0.5% of invoice price to account for
/// wallet rounding and network fee differences.
pub const SLIPPAGE_TOLERANCE: f64 = 0.995;

/// Minimum payment as a fraction of invoice price to accept as underpaid
/// and extend expiry. Prevents dust-spam attacks that keep invoices alive.
pub const DUST_THRESHOLD_FRACTION: f64 = 0.01; // 1% of invoice price
pub const DUST_THRESHOLD_MIN_ZATOSHIS: i64 = 10_000; // 0.0001 ZEC absolute floor

pub struct DecryptedOutput {
    pub memo: String,
    pub amount_zec: f64,
    pub amount_zatoshis: u64,
    pub recipient_raw: [u8; 43],
}

/// Pre-computed key for a merchant. Only External scope is needed
/// since CipherPay only detects incoming payments (not change outputs).
pub struct CachedKeys {
    pub pivk_external: PreparedIncomingViewingKey,
}

/// Prepare cached keys from a viewing key string (UIVK or legacy UFVK).
/// Call once per merchant, reuse across scans.
pub fn prepare_keys(key_str: &str) -> Result<CachedKeys> {
    let ivk = parse_orchard_ivk(key_str)?;
    let pivk_external = PreparedIncomingViewingKey::new(&ivk);
    Ok(CachedKeys { pivk_external })
}

/// Parse an Orchard IncomingViewingKey from either a UIVK or UFVK string.
pub fn parse_orchard_ivk(key_str: &str) -> Result<IncomingViewingKey> {
    if key_str.starts_with("uivk") || key_str.starts_with("uivktest") {
        parse_ivk_from_uivk(key_str)
    } else {
        let fvk = parse_orchard_fvk(key_str)?;
        Ok(fvk.to_ivk(Scope::External))
    }
}

/// Parse an Orchard IVK from a viewing key string, also returning the network.
/// Used for address derivation where we need the network for UA encoding.
pub fn parse_key_with_network(key_str: &str) -> Result<(NetworkType, IncomingViewingKey)> {
    if key_str.starts_with("uivk") || key_str.starts_with("uivktest") {
        let (network, _, uivk) =
            Uivk::decode(key_str).map_err(|e| anyhow::anyhow!("UIVK decode failed: {:?}", e))?;
        let ivk_bytes = uivk
            .items()
            .iter()
            .find_map(|ivk| match ivk {
                Ivk::Orchard(data) => Some(*data),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("No Orchard IVK found in UIVK"))?;
        let ivk = IncomingViewingKey::from_bytes(&ivk_bytes)
            .into_option()
            .ok_or_else(|| anyhow::anyhow!("Failed to parse Orchard IVK from bytes"))?;
        Ok((network, ivk))
    } else {
        let (network, _, _) =
            Ufvk::decode(key_str).map_err(|e| anyhow::anyhow!("UFVK decode failed: {:?}", e))?;
        let fvk = parse_orchard_fvk(key_str)?;
        Ok((network, fvk.to_ivk(Scope::External)))
    }
}

/// Parse an Orchard IVK directly from a UIVK string.
fn parse_ivk_from_uivk(uivk_str: &str) -> Result<IncomingViewingKey> {
    let (_network, _, uivk) =
        Uivk::decode(uivk_str).map_err(|e| anyhow::anyhow!("UIVK decode failed: {:?}", e))?;

    let ivk_bytes = uivk
        .items()
        .iter()
        .find_map(|ivk| match ivk {
            Ivk::Orchard(data) => Some(*data),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("No Orchard IVK found in UIVK"))?;

    IncomingViewingKey::from_bytes(&ivk_bytes)
        .into_option()
        .ok_or_else(|| anyhow::anyhow!("Failed to parse Orchard IVK from bytes"))
}

/// Derive a UIVK string from a UFVK string. Extracts the External IVK
/// and encodes it as a proper UIVK (ZIP 316).
pub fn derive_uivk_from_ufvk(ufvk_str: &str) -> Result<String> {
    let (network, _, _) =
        Ufvk::decode(ufvk_str).map_err(|e| anyhow::anyhow!("UFVK decode failed: {:?}", e))?;

    let fvk = parse_orchard_fvk(ufvk_str)?;
    let ivk = fvk.to_ivk(Scope::External);
    let ivk_bytes = ivk.to_bytes();

    let uivk = Uivk::try_from_items(Revision::R0, vec![Uitem::Data(Ivk::Orchard(ivk_bytes))])
        .map_err(|e| anyhow::anyhow!("UIVK construction failed: {:?}", e))?;

    Ok(uivk.encode(&network))
}

/// Why raw transaction bytes were refused.
#[derive(Debug, thiserror::Error)]
pub enum TxError {
    #[error("Invalid txid: expected 64 hex characters")]
    InvalidTxid,
    #[error("Raw transaction is not hex: {0}")]
    Decode(#[from] hex::FromHexError),
    #[error("{0}")]
    Parse(String),
    #[error("Raw transaction has {0} trailing bytes")]
    TrailingBytes(usize),
    #[error("Txid mismatch: asked for {expected}, the bytes are {actual}")]
    TxidMismatch { expected: String, actual: String },
}

/// A parsed transaction whose bytes hash to the txid it was requested or announced under.
///
/// Decryption only accepts this type, so bytes from the explorer cannot be read without the
/// check. It does not show that the transaction is valid or mined: proofs and signatures are
/// not verified, and the explorer is trusted for confirmations.
#[derive(Debug)]
pub struct CheckedTransaction {
    tx: Transaction,
    txid: String,
}

impl CheckedTransaction {
    pub fn parse(expected_txid: &str, raw_hex: &str) -> std::result::Result<Self, TxError> {
        if expected_txid.len() != 64 || !expected_txid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TxError::InvalidTxid);
        }
        let bytes = hex::decode(raw_hex)?;
        let (tx, read) = parse_transaction(&bytes)?;
        if read != bytes.len() {
            return Err(TxError::TrailingBytes(bytes.len() - read));
        }
        let txid = tx.txid().to_string();
        if !txid.eq_ignore_ascii_case(expected_txid) {
            super::metrics::global().record_txid_mismatch();
            tracing::error!(
                expected = expected_txid,
                actual = %txid,
                "The explorer returned the bytes of a different transaction"
            );
            return Err(TxError::TxidMismatch { expected: expected_txid.to_string(), actual: txid });
        }
        Ok(Self { tx, txid })
    }

    /// The txid computed from the bytes, in lower case.
    pub fn txid(&self) -> &str {
        &self.txid
    }
}

/// Parse a raw transaction and return it with the number of bytes read.
///
/// Transactions from v5 through v7 carry their own consensus branch ID.
/// The library validates it, including NU8 (0x42e13092). The branch
/// argument below is used only for legacy v4 transactions, which NU7 no longer
/// accepts. A parse failure is returned as an error, never as "no outputs", so a
/// future network upgrade the parser does not know is visible instead of silently
/// hiding payments.
fn parse_transaction(bytes: &[u8]) -> std::result::Result<(Transaction, usize), TxError> {
    let mut cursor = Cursor::new(bytes);
    let tx = Transaction::read(&mut cursor, BranchId::Nu6_3)
        .map_err(|e| TxError::Parse(format!("Transaction parse failed: {e}")))?;
    Ok((tx, cursor.position() as usize))
}

/// Trial-decrypt all Orchard and Ironwood outputs using pre-computed keys (fast path).
pub fn decrypt_with_keys(checked: &CheckedTransaction, keys: &CachedKeys) -> Vec<DecryptedOutput> {
    let tx = &checked.tx;
    let mut outputs = Vec::new();

    // Decrypt Orchard bundle (v5 and later)
    if let Some(bundle) = tx.orchard_bundle() {
        for action in bundle.actions().iter() {
            let domain = OrchardDomain::for_action(action);
            let pivk = &keys.pivk_external;
            if let Some((note, _recipient, memo)) = try_note_decryption(&domain, pivk, action) {
                outputs.push(decrypted_output_from_note(&note, &memo));
            }
        }
    }

    // Decrypt Ironwood bundle (v6 and later)
    if let Some(bundle) = tx.ironwood_bundle() {
        for action in bundle.actions().iter() {
            let domain = IronwoodDomain::for_action(action);
            let pivk = &keys.pivk_external;
            if let Some((note, _recipient, memo)) = try_note_decryption(&domain, pivk, action) {
                outputs.push(decrypted_output_from_note(&note, &memo));
            }
        }
    }

    outputs
}

/// Parse a UFVK string and extract the Orchard FullViewingKey.
pub(crate) fn parse_orchard_fvk(ufvk_str: &str) -> Result<FullViewingKey> {
    let (_network, _, ufvk) =
        Ufvk::decode(ufvk_str).map_err(|e| anyhow::anyhow!("UFVK decode failed: {:?}", e))?;

    let orchard_fvk_bytes = ufvk
        .items()
        .iter()
        .find_map(|fvk| match fvk {
            Fvk::Orchard(data) => Some(data.clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("No Orchard FVK found in UFVK"))?;

    FullViewingKey::from_bytes(&orchard_fvk_bytes)
        .ok_or_else(|| anyhow::anyhow!("Failed to parse Orchard FVK from bytes"))
}

/// Extract a DecryptedOutput from a decrypted note and memo.
fn decrypted_output_from_note(note: &orchard::Note, memo: &[u8; 512]) -> DecryptedOutput {
    let recipient_raw = note.recipient().to_raw_address_bytes();
    let memo_bytes = memo.as_slice();
    let memo_len = memo_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(memo_bytes.len());

    let memo_text = if memo_len > 0 {
        String::from_utf8(memo_bytes[..memo_len].to_vec()).unwrap_or_default()
    } else {
        String::new()
    };

    let amount_zatoshis = note.value().inner();
    let amount_zec = amount_zatoshis as f64 / 100_000_000.0;

    if !memo_text.trim().is_empty() {
        tracing::debug!(
            has_memo = true,
            memo_len = memo_text.len(),
            amount_zec,
            "Decrypted shielded output"
        );
    }

    DecryptedOutput {
        memo: memo_text,
        amount_zec,
        amount_zatoshis,
        recipient_raw,
    }
}

/// Trial-decrypt ALL Orchard and Ironwood outputs using a viewing key (UIVK or UFVK).
/// External scope only -- sufficient for incoming payment detection.
pub fn decrypt_all_outputs_ivk(checked: &CheckedTransaction, key_str: &str) -> Vec<DecryptedOutput> {
    match prepare_keys(key_str) {
        Ok(keys) => decrypt_with_keys(checked, &keys),
        Err(e) => {
            tracing::debug!(error = %e, "Viewing key parsing failed");
            vec![]
        }
    }
}

/// Trial-decrypt ALL Orchard and Ironwood outputs using a UFVK (both scopes).
/// Used for fee detection where CipherPay's own FEE_UFVK needs full scope scanning.
pub fn decrypt_all_outputs(checked: &CheckedTransaction, ufvk_str: &str) -> Vec<DecryptedOutput> {
    let fvk = match parse_orchard_fvk(ufvk_str) {
        Ok(fvk) => fvk,
        Err(e) => {
            tracing::debug!(error = %e, "UFVK parsing failed");
            return vec![];
        }
    };

    let tx = &checked.tx;

    let mut outputs = Vec::new();

    // Decrypt Orchard bundle (both scopes)
    if let Some(bundle) = tx.orchard_bundle() {
        for action in bundle.actions().iter() {
            let domain = OrchardDomain::for_action(action);
            for scope in [Scope::External, Scope::Internal] {
                let ivk = fvk.to_ivk(scope);
                let prepared_ivk = PreparedIncomingViewingKey::new(&ivk);
                if let Some((note, _recipient, memo)) =
                    try_note_decryption(&domain, &prepared_ivk, action)
                {
                    outputs.push(decrypted_output_from_note(&note, &memo));
                }
            }
        }
    }

    // Decrypt Ironwood bundle (both scopes)
    if let Some(bundle) = tx.ironwood_bundle() {
        for action in bundle.actions().iter() {
            let domain = IronwoodDomain::for_action(action);
            for scope in [Scope::External, Scope::Internal] {
                let ivk = fvk.to_ivk(scope);
                let prepared_ivk = PreparedIncomingViewingKey::new(&ivk);
                if let Some((note, _recipient, memo)) =
                    try_note_decryption(&domain, &prepared_ivk, action)
                {
                    outputs.push(decrypted_output_from_note(&note, &memo));
                }
            }
        }
    }

    outputs
}

/// Extracts memo text from raw memo bytes (512 bytes in Zcash).
#[allow(dead_code)]
fn memo_bytes_to_text(memo_bytes: &[u8]) -> Option<String> {
    if memo_bytes.is_empty() {
        return None;
    }

    match memo_bytes[0] {
        0xF6 => None,
        0xFF => None,
        _ => {
            let end = memo_bytes
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(memo_bytes.len());

            String::from_utf8(memo_bytes[..end].to_vec()).ok()
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn test_memo_bytes_to_text() {
        let mut memo = vec![0u8; 512];
        let text = b"CP-A7F3B2C1";
        memo[..text.len()].copy_from_slice(text);
        assert_eq!(memo_bytes_to_text(&memo), Some("CP-A7F3B2C1".to_string()));

        let memo = vec![0xF6; 512];
        assert_eq!(memo_bytes_to_text(&memo), None);

        let mut memo = vec![0u8; 512];
        memo[0] = 0xFF;
        assert_eq!(memo_bytes_to_text(&memo), None);
    }

    /// Testnet UFVK the scheduled registration smoke test posts to
    /// `POST /api/merchants`. It is the Orchard viewing key of a published,
    /// throwaway spending key (SHA-256 of a fixed label, next valid counter), so
    /// it holds no funds and anyone can regenerate it.
    #[test]
    fn registration_smoke_fixture_is_a_valid_testnet_ufvk() {
        use sha2::{Digest, Sha256};
        let sk = (0u32..)
            .find_map(|counter| {
                let seed: [u8; 32] = Sha256::new()
                    .chain_update(b"cipherpay testnet registration smoke test")
                    .chain_update(counter.to_le_bytes())
                    .finalize()
                    .into();
                Option::<orchard::keys::SpendingKey>::from(orchard::keys::SpendingKey::from_bytes(seed))
            })
            .unwrap();
        let fvk = FullViewingKey::from(&sk);
        let ufvk = Ufvk::try_from_items(Revision::R0, vec![Uitem::Data(Fvk::Orchard(fvk.to_bytes()))])
            .unwrap()
            .encode(&NetworkType::Test);
        let fixture: &str = include_str!("../../tests/fixtures/testnet-registration-ufvk.txt").trim();
        assert_eq!(fixture, ufvk.as_str(), "regenerate tests/fixtures/testnet-registration-ufvk.txt");
        assert!(derive_uivk_from_ufvk(fixture).unwrap().starts_with("uivktest"));
        assert!(crate::validation::validate_viewing_key_network("ufvk", fixture, true).is_ok());
    }

    // Real testnet transactions around NU7 activation (testnet height 4,465,026).
    // Pre-activation transactions carry NU6.3 branch 0x37A5165B; activation and later
    // carry NU7 branch 0x77190AD9. The expected txids pin the parsed bytes.
    const NU7_FIXTURES: &[(&str, &str, u32, &str)] = &[
        (
            "pre_activation_v6_coinbase_4465025",
            include_str!("fixtures/nu7_testnet/pre_activation_v6_coinbase_4465025.hex"),
            0x37A5_165B,
            "d501345693ac4c2ca5855258f5ec55389abbfa0fc71f12d79384d8b305e4e1d3",
        ),
        (
            "pre_activation_v5_4465025",
            include_str!("fixtures/nu7_testnet/pre_activation_v5_4465025.hex"),
            0x37A5_165B,
            "d759e629035fc77989d8b3253d16660e5cd3beef33bd8a011ba335d0f44d7bb8",
        ),
        (
            "activation_v6_coinbase_4465026",
            include_str!("fixtures/nu7_testnet/activation_v6_coinbase_4465026.hex"),
            0x7719_0AD9,
            "98ccf227cfa19e8ad89312500bf724090997443e6ae0656e33b2d5cec99bb608",
        ),
        (
            "activation_v5_4465026",
            include_str!("fixtures/nu7_testnet/activation_v5_4465026.hex"),
            0x7719_0AD9,
            "a85b0f6a352b9699d4221a93eeadbab457862c4dec2a3ac7ccd0d2f034fc89ea",
        ),
        (
            "post_v6_orchard7_ironwood2_4513429",
            include_str!("fixtures/nu7_testnet/post_v6_orchard7_ironwood2_4513429.hex"),
            0x7719_0AD9,
            "462b5634f6e8bf8892db9c81260057957ac14e7bb3d8427a3dd165918a5cec25",
        ),
    ];

    fn test_ufvk() -> String {
        let sk = orchard::keys::SpendingKey::from_bytes([7u8; 32]).unwrap();
        let fvk = FullViewingKey::from(&sk);
        Ufvk::try_from_items(
            Revision::R0,
            vec![Uitem::Data(Fvk::Orchard(fvk.to_bytes()))],
        )
        .unwrap()
        .encode(&NetworkType::Test)
    }

    #[test]
    fn nu6_3_and_nu7_testnet_transactions_parse() {
        for (name, raw_hex, branch, txid) in NU7_FIXTURES {
            let bytes = hex::decode(raw_hex.trim()).unwrap();
            let header_branch = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            assert_eq!(header_branch, *branch, "{name}: fixture header branch");

            for requested in [txid.to_string(), txid.to_uppercase()] {
                let checked = CheckedTransaction::parse(&requested, raw_hex.trim())
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(u32::from(checked.tx.consensus_branch_id()), *branch, "{name}");
                assert_eq!(checked.txid(), *txid, "{name}: txid");
            }
        }
    }

    #[test]
    fn nu7_orchard_and_ironwood_bundles_are_read() {
        let (_, raw_hex, _, _) = NU7_FIXTURES[4];
        let tx = parse_transaction(&hex::decode(raw_hex.trim()).unwrap()).unwrap().0;
        assert_eq!(tx.orchard_bundle().map(|b| b.actions().len()), Some(7));
        assert_eq!(tx.ironwood_bundle().map(|b| b.actions().len()), Some(2));

        let (_, coinbase_hex, _, _) = NU7_FIXTURES[2];
        let coinbase = parse_transaction(&hex::decode(coinbase_hex.trim()).unwrap()).unwrap().0;
        assert_eq!(
            coinbase.ironwood_bundle().map(|b| b.actions().len()),
            Some(1)
        );
    }

    #[test]
    fn nu7_trial_decryption_runs_for_every_caller_path() {
        // A key unrelated to these transactions must decrypt nothing, without error,
        // through each entry point the scanner, x402 and session deposits use.
        let ufvk = test_ufvk();
        let keys = prepare_keys(&ufvk).unwrap();
        for (name, raw_hex, _, txid) in NU7_FIXTURES {
            let tx = CheckedTransaction::parse(txid, raw_hex.trim()).unwrap();
            assert!(decrypt_with_keys(&tx, &keys).is_empty(), "{name}");
            assert!(decrypt_all_outputs_ivk(&tx, &ufvk).is_empty(), "{name}");
            assert!(decrypt_all_outputs(&tx, &ufvk).is_empty(), "{name}");
        }
    }

    #[test]
    fn nu8_activation_and_v7_shielded_bundles() {
        use zcash_primitives::transaction::{TransactionData, TxVersion};
        use zcash_protocol::consensus::{Network, NetworkUpgrade, Parameters};

        for (network, height) in [
            (Network::MainNetwork, 3_685_000u32),
            (Network::TestNetwork, 4_726_000),
        ] {
            assert_eq!(
                network.activation_height(NetworkUpgrade::Nu8),
                Some(height.into())
            );
            assert_eq!(
                BranchId::for_height(&network, (height - 1).into()),
                BranchId::Nu7
            );
            assert_eq!(BranchId::for_height(&network, height.into()), BranchId::Nu8);
        }
        // Rewrap real encrypted actions in a synthetic v7 envelope. This exercises
        // decoding and trial decryption only, not consensus or proof verification.
        let prior = parse_transaction(&hex::decode(NU7_FIXTURES[4].1.trim()).unwrap()).unwrap().0;
        let data = TransactionData::from_parts_v7(
            BranchId::Nu8,
            0,
            4_726_020u32.into(),
            None,
            None,
            prior.orchard_bundle().cloned(),
            prior.ironwood_bundle().cloned(),
            Default::default(),
        )
        .unwrap();
        let tx = data.freeze().unwrap();
        let mut bytes = vec![];
        tx.write(&mut bytes).unwrap();
        assert_eq!(&bytes[8..12], &0x42e1_3092u32.to_le_bytes());
        let parsed = parse_transaction(&bytes).unwrap().0;
        assert_eq!(parsed.version(), TxVersion::V7);
        assert_eq!(parsed.consensus_branch_id(), BranchId::Nu8);
        assert_eq!(parsed.txid(), tx.txid());
        assert_eq!(parsed.orchard_bundle().unwrap().actions().len(), 7);
        assert_eq!(parsed.ironwood_bundle().unwrap().actions().len(), 2);

        let raw = hex::encode(&bytes);
        let txid = tx.txid().to_string();
        let checked = CheckedTransaction::parse(&txid, &raw).unwrap();
        let ufvk = test_ufvk();
        let keys = prepare_keys(&ufvk).unwrap();
        assert!(decrypt_with_keys(&checked, &keys).is_empty());
        assert!(decrypt_all_outputs_ivk(&checked, &ufvk).is_empty());
        assert!(decrypt_all_outputs(&checked, &ufvk).is_empty());
        assert!(CheckedTransaction::parse(&txid, &raw[..raw.len() - 2]).is_err());
    }

    /// A v7 transaction paying 1,234,567 (Orchard) plus 765,433 (Ironwood) zatoshis to one
    /// receiver. Returns its hex, the merchant's UFVK and the receiver.
    pub fn payment_to_test_merchant() -> (String, String, [u8; 43]) {
        payment_with_memo("CP-TEST")
    }

    pub fn payment_with_memo(text: &str) -> (String, String, [u8; 43]) {
        use orchard::{
            bundle::Authorized,
            note::{ExtractedNoteCommitment, NoteVersion, RandomSeed, Rho},
            note_encryption::OrchardNoteEncryption,
            value::NoteValue,
            Action, Bundle, Note,
        };
        use zcash_note_encryption::Domain;
        use zcash_primitives::transaction::TransactionData;
        use zcash_protocol::value::ZatBalance;

        // Only the scanner reads this fixture. Replacing the first output of each
        // bundle invalidates the original proofs and signatures by design.
        let prior = parse_transaction(&hex::decode(NU7_FIXTURES[4].1.trim()).unwrap()).unwrap().0;
        let ufvk = test_ufvk();
        let uivk = derive_uivk_from_ufvk(&ufvk).unwrap();
        let recipient = parse_orchard_ivk(&uivk).unwrap().address_at(7u32);
        let with_note = |bundle: &Bundle<Authorized, ZatBalance>, version, amount| {
            let mut actions = bundle.actions().clone();
            let action = &actions.head;
            let rho = Rho::from_bytes(&action.nullifier().to_bytes()).unwrap();
            let seed = RandomSeed::from_bytes([17; 32], &rho).unwrap();
            let note = Note::from_parts(recipient, NoteValue::from_raw(amount), rho, seed, version)
                .unwrap();
            let mut memo = [0; 512];
            memo[..text.len()].copy_from_slice(text.as_bytes());
            // Encryption uses the note's own version for the plaintext lead byte.
            let encryptor = OrchardNoteEncryption::new(None, note, memo);
            let mut encrypted = action.encrypted_note().clone();
            encrypted.epk_bytes = OrchardDomain::epk_bytes(encryptor.epk()).0;
            encrypted.enc_ciphertext = encryptor.encrypt_note_plaintext();
            actions.head = Action::from_parts(
                *action.nullifier(),
                action.rk().clone(),
                ExtractedNoteCommitment::from(note.commitment()),
                encrypted,
                action.cv_net().clone(),
                action.authorization().clone(),
            )
            .unwrap();
            Bundle::try_from_parts(
                actions,
                *bundle.flags(),
                *bundle.value_balance(),
                *bundle.anchor(),
                bundle.authorization().clone(),
                bundle.bundle_version(),
            )
            .unwrap()
        };
        let tx = TransactionData::from_parts_v7(
            BranchId::Nu8,
            0,
            4_726_020u32.into(),
            None,
            None,
            Some(with_note(
                prior.orchard_bundle().unwrap(),
                NoteVersion::V2,
                1_234_567,
            )),
            Some(with_note(
                prior.ironwood_bundle().unwrap(),
                NoteVersion::V3,
                765_433,
            )),
            Default::default(),
        )
        .unwrap()
        .freeze()
        .unwrap();
        let mut bytes = vec![];
        tx.write(&mut bytes).unwrap();
        (hex::encode(bytes), ufvk, recipient.to_raw_address_bytes())
    }

    /// The txid of `payment_to_test_merchant`, which is the same on every call.
    pub fn payment_txid() -> &'static str {
        static TXID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        TXID.get_or_init(|| {
            txid_of(&payment_to_test_merchant().0)
        })
    }

    pub fn txid_of(raw_hex: &str) -> String {
        parse_transaction(&hex::decode(raw_hex).unwrap()).unwrap().0.txid().to_string()
    }

    #[test]
    fn bytes_of_another_transaction_are_refused() {
        let requested = NU7_FIXTURES[0].3;
        let payment = payment_to_test_merchant().0;
        let before = crate::scanner::metrics::global().snapshot().txid_mismatches;
        match CheckedTransaction::parse(requested, &payment) {
            Err(TxError::TxidMismatch { expected, actual }) => {
                assert_eq!((expected.as_str(), actual.as_str()), (requested, payment_txid()));
            }
            other => panic!("{other:?}"),
        }
        assert!(crate::scanner::metrics::global().snapshot().txid_mismatches > before);
    }

    #[test]
    fn malformed_txids_and_bytes_are_refused() {
        let raw = payment_to_test_merchant().0;
        let txid = payment_txid();
        let parse = CheckedTransaction::parse;
        assert!(matches!(parse("abc", &raw), Err(TxError::InvalidTxid)));
        assert!(matches!(parse(&"g".repeat(64), &raw), Err(TxError::InvalidTxid)));
        assert!(matches!(parse(txid, "zz"), Err(TxError::Decode(_))));
        assert!(matches!(parse(txid, ""), Err(TxError::Parse(_))));
        assert!(matches!(parse(txid, "dead"), Err(TxError::Parse(_))));
        assert!(matches!(parse(txid, &format!("{raw}00")), Err(TxError::TrailingBytes(1))));
    }

    #[test]
    fn nu8_decrypts_both_pools_for_the_expected_invoice_receiver() {
        let (raw, ufvk, recipient) = payment_to_test_merchant();
        let uivk = derive_uivk_from_ufvk(&ufvk).unwrap();
        let keys = prepare_keys(&uivk).unwrap();
        let tx = CheckedTransaction::parse(payment_txid(), &raw).unwrap();
        for outputs in [
            decrypt_with_keys(&tx, &keys),
            decrypt_all_outputs_ivk(&tx, &uivk),
            decrypt_all_outputs(&tx, &ufvk),
        ] {
            assert_eq!(outputs.len(), 2);
            assert_eq!(outputs[0].amount_zatoshis, 1_234_567);
            assert_eq!(outputs[1].amount_zatoshis, 765_433);
            for output in outputs {
                assert_eq!(output.memo, "CP-TEST");
                assert_eq!(output.recipient_raw, recipient);
            }
        }
    }

    #[test]
    fn unknown_branch_id_is_an_error_not_an_empty_result() {
        let (_, raw_hex, _, txid) = NU7_FIXTURES[3];
        let mut bytes = hex::decode(raw_hex.trim()).unwrap();
        bytes[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let mangled = hex::encode(bytes);
        assert!(matches!(CheckedTransaction::parse(txid, &mangled), Err(TxError::Parse(_))));
    }
}
