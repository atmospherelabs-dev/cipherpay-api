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

/// Trial-decrypt all Orchard and Ironwood outputs using pre-computed keys (fast path).
pub fn validate_raw_transaction(raw_hex: &str) -> Result<()> {
    let bytes = hex::decode(raw_hex)?;
    anyhow::ensure!(bytes.len() >= 4, "Truncated raw transaction");
    parse_transaction(&bytes)?;
    Ok(())
}

/// Parse a raw transaction.
///
/// Transactions from v5 through v7 carry their own consensus branch ID.
/// The library validates it, including NU8 (0x42e13092). The branch
/// argument below is used only for legacy v4 transactions, which NU7 no longer
/// accepts. A parse failure is returned as an error, never as "no outputs", so a
/// future network upgrade the parser does not know is visible instead of silently
/// hiding payments.
fn parse_transaction(bytes: &[u8]) -> Result<Transaction> {
    Transaction::read(&mut Cursor::new(bytes), BranchId::Nu6_3)
        .map_err(|e| anyhow::anyhow!("Transaction parse failed: {e}"))
}

pub fn try_decrypt_with_keys(raw_hex: &str, keys: &CachedKeys) -> Result<Vec<DecryptedOutput>> {
    let tx_bytes = hex::decode(raw_hex)?;
    if tx_bytes.len() < 4 {
        return Ok(vec![]);
    }

    let tx = parse_transaction(&tx_bytes)?;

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

    Ok(outputs)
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

/// Trial-decrypt all Orchard outputs using a viewing key (UIVK or UFVK).
/// Returns the first successfully decrypted output.
pub fn try_decrypt_outputs(raw_hex: &str, key_str: &str) -> Result<Option<DecryptedOutput>> {
    let results = try_decrypt_all_outputs_ivk(raw_hex, key_str)?;
    Ok(results.into_iter().next())
}

/// Trial-decrypt ALL Orchard and Ironwood outputs using a viewing key (UIVK or UFVK).
/// External scope only -- sufficient for incoming payment detection.
pub fn try_decrypt_all_outputs_ivk(raw_hex: &str, key_str: &str) -> Result<Vec<DecryptedOutput>> {
    let tx_bytes = hex::decode(raw_hex)?;
    if tx_bytes.len() < 4 {
        return Ok(vec![]);
    }

    let ivk = match parse_orchard_ivk(key_str) {
        Ok(ivk) => ivk,
        Err(e) => {
            tracing::debug!(error = %e, "Viewing key parsing failed");
            return Ok(vec![]);
        }
    };

    let prepared_ivk = PreparedIncomingViewingKey::new(&ivk);

    let tx = parse_transaction(&tx_bytes)?;

    let mut outputs = Vec::new();

    // Decrypt Orchard bundle
    if let Some(bundle) = tx.orchard_bundle() {
        for action in bundle.actions().iter() {
            let domain = OrchardDomain::for_action(action);
            if let Some((note, _recipient, memo)) =
                try_note_decryption(&domain, &prepared_ivk, action)
            {
                outputs.push(decrypted_output_from_note(&note, &memo));
            }
        }
    }

    // Decrypt Ironwood bundle
    if let Some(bundle) = tx.ironwood_bundle() {
        for action in bundle.actions().iter() {
            let domain = IronwoodDomain::for_action(action);
            if let Some((note, _recipient, memo)) =
                try_note_decryption(&domain, &prepared_ivk, action)
            {
                outputs.push(decrypted_output_from_note(&note, &memo));
            }
        }
    }

    Ok(outputs)
}

/// Trial-decrypt ALL Orchard and Ironwood outputs using a UFVK (both scopes).
/// Used for fee detection where CipherPay's own FEE_UFVK needs full scope scanning.
pub fn try_decrypt_all_outputs(raw_hex: &str, ufvk_str: &str) -> Result<Vec<DecryptedOutput>> {
    let tx_bytes = hex::decode(raw_hex)?;
    if tx_bytes.len() < 4 {
        return Ok(vec![]);
    }

    let fvk = match parse_orchard_fvk(ufvk_str) {
        Ok(fvk) => fvk,
        Err(e) => {
            tracing::debug!(error = %e, "UFVK parsing failed");
            return Ok(vec![]);
        }
    };

    let tx = parse_transaction(&tx_bytes)?;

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

    Ok(outputs)
}

/// Returns just the memo string (convenience wrapper).
#[allow(dead_code)]
pub fn try_decrypt_memo(raw_hex: &str, ufvk: &str) -> Result<Option<String>> {
    match try_decrypt_outputs(raw_hex, ufvk)? {
        Some(output) => Ok(Some(output.memo)),
        None => Ok(None),
    }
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
pub(super) mod tests {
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

    #[test]
    fn test_try_decrypt_stub_returns_none() {
        let result = try_decrypt_memo("deadbeef", "uviewtest1dummy").unwrap();
        assert_eq!(result, None);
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

            validate_raw_transaction(raw_hex.trim())
                .unwrap_or_else(|e| panic!("{name}: validate failed: {e}"));
            let tx = parse_transaction(&bytes).unwrap();
            assert_eq!(u32::from(tx.consensus_branch_id()), *branch, "{name}");
            assert_eq!(tx.txid().to_string(), *txid, "{name}: txid");
        }
    }

    #[test]
    fn nu7_orchard_and_ironwood_bundles_are_read() {
        let (_, raw_hex, _, _) = NU7_FIXTURES[4];
        let tx = parse_transaction(&hex::decode(raw_hex.trim()).unwrap()).unwrap();
        assert_eq!(tx.orchard_bundle().map(|b| b.actions().len()), Some(7));
        assert_eq!(tx.ironwood_bundle().map(|b| b.actions().len()), Some(2));

        let (_, coinbase_hex, _, _) = NU7_FIXTURES[2];
        let coinbase = parse_transaction(&hex::decode(coinbase_hex.trim()).unwrap()).unwrap();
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
        for (name, raw_hex, _, _) in NU7_FIXTURES {
            let raw_hex = raw_hex.trim();
            assert!(
                try_decrypt_with_keys(raw_hex, &keys).unwrap().is_empty(),
                "{name}"
            );
            assert!(
                try_decrypt_all_outputs_ivk(raw_hex, &ufvk)
                    .unwrap()
                    .is_empty(),
                "{name}"
            );
            assert!(
                try_decrypt_all_outputs(raw_hex, &ufvk).unwrap().is_empty(),
                "{name}"
            );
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
        let prior = parse_transaction(&hex::decode(NU7_FIXTURES[4].1.trim()).unwrap()).unwrap();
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
        let parsed = parse_transaction(&bytes).unwrap();
        assert_eq!(parsed.version(), TxVersion::V7);
        assert_eq!(parsed.consensus_branch_id(), BranchId::Nu8);
        assert_eq!(parsed.txid(), tx.txid());
        assert_eq!(parsed.orchard_bundle().unwrap().actions().len(), 7);
        assert_eq!(parsed.ironwood_bundle().unwrap().actions().len(), 2);

        let raw = hex::encode(&bytes);
        validate_raw_transaction(&raw).unwrap();
        let ufvk = test_ufvk();
        let keys = prepare_keys(&ufvk).unwrap();
        assert!(try_decrypt_with_keys(&raw, &keys).unwrap().is_empty());
        assert!(try_decrypt_all_outputs_ivk(&raw, &ufvk).unwrap().is_empty());
        assert!(try_decrypt_all_outputs(&raw, &ufvk).unwrap().is_empty());
        assert!(validate_raw_transaction(&raw[..raw.len() - 2]).is_err());
    }

    /// A v7 transaction paying 1,234,567 (Orchard) plus 765,433 (Ironwood) zatoshis to one
    /// receiver. Returns its hex, the merchant's UFVK and the receiver.
    pub fn payment_to_test_merchant() -> (String, String, [u8; 43]) {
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
        let prior = parse_transaction(&hex::decode(NU7_FIXTURES[4].1.trim()).unwrap()).unwrap();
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
            memo[..7].copy_from_slice(b"CP-TEST");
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

    #[test]
    fn nu8_decrypts_both_pools_for_the_expected_invoice_receiver() {
        let (raw, ufvk, recipient) = payment_to_test_merchant();
        let uivk = derive_uivk_from_ufvk(&ufvk).unwrap();
        let keys = prepare_keys(&uivk).unwrap();
        for outputs in [
            try_decrypt_with_keys(&raw, &keys).unwrap(),
            try_decrypt_all_outputs_ivk(&raw, &uivk).unwrap(),
            try_decrypt_all_outputs(&raw, &ufvk).unwrap(),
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
        let (_, raw_hex, _, _) = NU7_FIXTURES[3];
        let mut bytes = hex::decode(raw_hex.trim()).unwrap();
        bytes[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let mangled = hex::encode(bytes);

        assert!(validate_raw_transaction(&mangled).is_err());
        let ufvk = test_ufvk();
        let keys = prepare_keys(&ufvk).unwrap();
        assert!(try_decrypt_with_keys(&mangled, &keys).is_err());
        assert!(try_decrypt_all_outputs_ivk(&mangled, &ufvk).is_err());
        assert!(try_decrypt_all_outputs(&mangled, &ufvk).is_err());
    }
}
