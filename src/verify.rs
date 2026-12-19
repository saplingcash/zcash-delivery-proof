//! The `verify-bundle` feature: checks the bundle's zk-SNARK and signatures offline, as a node does,
//! with orchard's `BatchValidator`. It builds the verifying key for the bundle's circuit version once per
//! process (seconds, and tens of MB), so it is off by default: a mined transaction's bundles are valid.
//!
//! The signatures sign the transaction's shielded signature hash (ZIP 244), which for a transaction with
//! transparent inputs commits to the values and scripts of the coins they spend. Those are not in the
//! transaction, so the caller gives them, as a node has them.
use std::sync::OnceLock;

use orchard::bundle::BatchValidator;
use orchard::circuit::{OrchardCircuitVersion, VerifyingKey};
use rand::rngs::SysRng;
use rand_core::UnwrapErr;
use zcash_primitives::transaction::sighash::{PrecomputedSighashData, SignableInput};
use zcash_protocol::value::Zatoshis;
use zcash_transparent::address::Script;
use zcash_transparent::bundle::TxOut;
use zcash_transparent::sighash::TransparentSigningContext;

use crate::tx::{bundle, read_tx};
use crate::{Error, Pool};

fn verifying_key(version: OrchardCircuitVersion) -> &'static VerifyingKey {
    static INSECURE_PRE_NU6_2: OnceLock<VerifyingKey> = OnceLock::new();
    static FIXED_POST_NU6_2: OnceLock<VerifyingKey> = OnceLock::new();
    static POST_NU6_3: OnceLock<VerifyingKey> = OnceLock::new();
    let cell = match version {
        OrchardCircuitVersion::InsecurePreNu6_2 => &INSECURE_PRE_NU6_2,
        OrchardCircuitVersion::FixedPostNu6_2 => &FIXED_POST_NU6_2,
        OrchardCircuitVersion::PostNu6_3 => &POST_NU6_3,
    };
    cell.get_or_init(|| VerifyingKey::build(version))
}

/// A coin a transparent input spends: its value and its scriptPubKey.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpentCoin {
    pub value: u64,
    pub script_pubkey: Vec<u8>,
}

/// Verifies the zk-SNARK, every spend-authorisation signature and the binding signature of the
/// transaction's bundle in `pool`, against the transaction's shielded signature hash. `spent`: the coins
/// its transparent inputs spend, in input order (empty for a transaction without transparent inputs). A
/// wrong value or script can only make a valid bundle fail, never an invalid one pass.
///
/// Orchard and Ironwood bundles only: a Sapling bundle's proofs are checked against the Sapling
/// circuits' parameters, which this library does not carry, so `Pool::Sapling` is refused.
pub fn verify_bundle(tx: &[u8], pool: Pool, spent: &[SpentCoin]) -> Result<(), Error> {
    if !pool.is_orchard_family() {
        return Err(Error::Unsupported("the bundle check covers Orchard and Ironwood bundles; a Sapling bundle's proofs need the Sapling parameters".into()));
    }
    let t = read_tx(tx)?;
    let b = bundle(&t, pool).ok_or_else(|| Error::Mismatch(format!("the transaction has no {pool:?} bundle")))?;
    let inputs = t.transparent_bundle().map(|tb| tb.vin().len()).unwrap_or(0);
    if spent.len() != inputs {
        return Err(Error::Mismatch(format!("{} spent coins given for {inputs} transparent inputs", spent.len())));
    }
    let coins = spent
        .iter()
        .zip(t.transparent_bundle().map(|tb| tb.vin()).unwrap_or(&[]))
        .map(|(c, i)| {
            let value = Zatoshis::from_u64(c.value).map_err(|_| Error::Mismatch("a spent coin's value is out of range".into()))?;
            Ok((i.prevout().clone(), TxOut::new(value, Script(zcash_script::script::Code(c.script_pubkey.clone())))))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let context = TransparentSigningContext::new(coins, Vec::new());
    let sighash: [u8; 32] = *PrecomputedSighashData::new_zip244_with_context(t.clone().into_data(), &(), &context)
        .map_err(|e| Error::Mismatch(format!("the shielded signature hash cannot be computed: {e:?}")))?
        .signature_hash(&SignableInput::Shielded)
        .map_err(|e| Error::Mismatch(format!("the shielded signature hash cannot be computed: {e}")))?
        .as_ref();
    let mut v = BatchValidator::new(verifying_key(b.bundle_version().circuit_version()));
    v.add_bundle(b, sighash).map_err(|e| Error::Mismatch(format!("the bundle cannot be verified with its circuit's key: {e:?}")))?;
    if v.validate(UnwrapErr(SysRng)) {
        Ok(())
    } else {
        Err(Error::Mismatch(format!("the {pool:?} bundle's zk-SNARK or signatures do not verify")))
    }
}
