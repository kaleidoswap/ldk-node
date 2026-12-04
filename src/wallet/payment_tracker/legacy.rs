// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::io::Error;
use std::ops::Deref;

use bitcoin::Txid;
use lightning::impl_writeable_tlv_based;
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::msgs::DecodeError;
use lightning::util::persist::KVStore;
use lightning::util::ser::{Readable, Writeable};

use super::{FundingRounds, FundingTxCandidate, TrackedOnchainPayment};
use crate::data_store::StorableObjectId;
use crate::io::utils::read_objects_with;
use crate::io::{
	ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE as PRIMARY,
	ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_SECONDARY_NAMESPACE as SECONDARY,
};
use crate::logger::LdkLogger;
use crate::payment::store::{Channel, TransactionType};
use crate::payment::{PaymentDetails, PaymentKind};
use crate::types::DynStore;

/// Wire format used in the Kaleido fork before upstream #1240 reused this namespace.
struct LegacyPendingPayment {
	id: PaymentId,
	details: Option<PaymentDetails>,
	conflicting_txids: Vec<Txid>,
	funding_channels: Vec<Channel>,
	candidates: Vec<FundingTxCandidate>,
	locked_rounds: Vec<Txid>,
	// Before #1232, this fork wrote locked rounds at type 12. Its writers never stored the
	// proposed splice intent at type 10.
	earlier_locked_rounds: Vec<Txid>,
}

impl_writeable_tlv_based!(LegacyPendingPayment, {
	(0, id, required),
	(2, details, option),
	(4, conflicting_txids, optional_vec),
	(6, funding_channels, optional_vec),
	(8, candidates, optional_vec),
	(10, locked_rounds, optional_vec),
	(12, earlier_locked_rounds, optional_vec),
});

impl LegacyPendingPayment {
	fn into_tracker(self) -> Result<TrackedOnchainPayment, DecodeError> {
		let mut channels = self.funding_channels;
		let txid = match self.details {
			Some(PaymentDetails {
				id, kind: PaymentKind::Onchain { txid, tx_type, .. }, ..
			}) if id == self.id => {
				// The old reader used the payment's classification when no channels had been
				// recorded at signing time.
				if let Some(TransactionType::InteractiveFunding { channels: classified }) = tx_type
				{
					if channels.is_empty() {
						channels = classified;
					}
				}
				Some(txid)
			},
			Some(_) => return Err(DecodeError::InvalidValue),
			None => None,
		};
		let locked = if self.earlier_locked_rounds.is_empty() {
			self.locked_rounds
		} else if self.locked_rounds.is_empty() {
			self.earlier_locked_rounds
		} else {
			return Err(DecodeError::InvalidValue);
		};
		let funding = FundingRounds { channels, rounds: self.candidates, locked };
		Ok(TrackedOnchainPayment {
			id: self.id,
			txid,
			conflicting_txids: self.conflicting_txids,
			funding: (funding != FundingRounds::default()).then_some(funding),
		})
	}
}

fn decode_exact<T: Readable>(mut bytes: &[u8]) -> Result<T, DecodeError> {
	let record = T::read(&mut bytes)?;
	if !bytes.is_empty() {
		return Err(DecodeError::InvalidValue);
	}
	Ok(record)
}

/// Validate the whole namespace before rewriting legacy rows. If a write is interrupted, the
/// next startup can read the mixture of formats. Canonical payment records are never rewritten.
pub(crate) async fn load_tracked_payments<L: Deref>(
	store: &DynStore, logger: L,
) -> Result<Vec<TrackedOnchainPayment>, Error>
where
	L::Target: LdkLogger,
{
	let mut rewrites = Vec::new();
	let entries = read_objects_with(store, PRIMARY, SECONDARY, None, logger, |key, bytes| {
		let entry = match decode_exact::<TrackedOnchainPayment>(bytes) {
			Ok(entry) => entry,
			Err(_) => {
				let entry = decode_exact::<LegacyPendingPayment>(bytes)?.into_tracker()?;
				rewrites.push((key.to_owned(), entry.encode()));
				entry
			},
		};
		if entry.id.encode_to_hex_str() != key {
			return Err(DecodeError::InvalidValue);
		}
		Ok(entry)
	})
	.await?;
	for (key, bytes) in rewrites {
		KVStore::write(store, PRIMARY, SECONDARY, &key, bytes).await?;
	}
	Ok(entries)
}

#[cfg(test)]
mod tests {
	use std::io::ErrorKind;

	use bitcoin::hashes::Hash;
	use bitcoin::secp256k1::PublicKey;
	use lightning::ln::types::ChannelId;
	use lightning::util::test_utils::TestLogger;

	use super::*;
	use crate::io::test_utils::InMemoryStore;
	use crate::payment::store::ConfirmationStatus;
	use crate::payment::{PaymentDirection, PaymentStatus};
	use crate::types::DynStoreWrapper;

	#[test]
	fn reads_pending_send_written_by_the_previous_daemon() {
		// Copied from the SQLite store of a regtest server running ldk-node 827e1c9,
		// stopped while its 50,000 sat send was still in the mempool.
		let bytes = crate::hex_utils::to_vec(concat!(
			"9e00209d93db5278cfa5b319b8024a5f7458da4b35c846029cc18a394917d4fddd114e02",
			"7a7900209d93db5278cfa5b319b8024a5f7458da4b35c846029cc18a394917d4fddd114e",
			"0201000328002600209d93db5278cfa5b319b8024a5f7458da4b35c846029cc18a394917",
			"d4fddd114e020202000401000508000000006b129fe60609090000000002faf080070800",
			"000000000449a8080201000a020000"
		))
		.unwrap();
		assert!(decode_exact::<TrackedOnchainPayment>(&bytes).is_err());
		let old = decode_exact::<LegacyPendingPayment>(&bytes).unwrap();
		let details = old.details.as_ref().unwrap();
		assert_eq!(details.amount_msat, Some(50_000_000));
		assert_eq!(details.fee_paid_msat, Some(281_000));
		let entry = old.into_tracker().unwrap();
		assert_eq!(
			entry.txid.unwrap().to_string(),
			"4e11ddfdd41749398ac19c0246c8354bda58745f4a02b819b3a5cf7852db939d"
		);
		assert!(entry.funding.is_none());
	}

	fn legacy_splice(id: PaymentId) -> LegacyPendingPayment {
		let txid = Txid::from_byte_array([2; 32]);
		let channel = Channel {
			channel_id: ChannelId([3; 32]),
			counterparty_node_id: PublicKey::from_slice(&[2; 33]).unwrap(),
		};
		let details = PaymentDetails::new(
			id,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding { channels: vec![channel] }),
			},
			Some(900_000),
			Some(4_000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		LegacyPendingPayment {
			id,
			details: Some(details),
			funding_channels: Vec::new(),
			conflicting_txids: vec![Txid::from_byte_array([5; 32])],
			candidates: vec![FundingTxCandidate {
				txid,
				amount_msat: Some(900_000),
				fee_paid_msat: Some(4_000),
				awaiting_broadcast: false,
			}],
			locked_rounds: vec![txid],
			earlier_locked_rounds: Vec::new(),
		}
	}

	#[tokio::test]
	async fn upgrades_legacy_splices_and_reopens_a_mixed_store() {
		let store: &DynStore = &DynStoreWrapper(InMemoryStore::new());
		let observed = legacy_splice(PaymentId([1; 32]));
		let observed_key = observed.id.encode_to_hex_str();
		let signed = LegacyPendingPayment {
			id: PaymentId([6; 32]),
			details: None,
			funding_channels: vec![Channel {
				channel_id: ChannelId([7; 32]),
				counterparty_node_id: PublicKey::from_slice(&[2; 33]).unwrap(),
			}],
			candidates: observed.candidates.clone(),
			conflicting_txids: vec![],
			locked_rounds: vec![],
			earlier_locked_rounds: observed.locked_rounds.clone(),
		};
		let current = TrackedOnchainPayment::new(
			PaymentId([8; 32]),
			Txid::from_byte_array([9; 32]),
			Vec::new(),
		);
		for (key, bytes) in [
			(observed_key.clone(), observed.encode()),
			(signed.id.encode_to_hex_str(), signed.encode()),
			(current.id.encode_to_hex_str(), current.encode()),
		] {
			KVStore::write(store, PRIMARY, SECONDARY, &key, bytes).await.unwrap();
		}
		for _ in 0..2 {
			let entries = load_tracked_payments(store, &TestLogger::new()).await.unwrap();
			assert_eq!(entries.len(), 3);
			assert!(entries.contains(&current));
			let converted = entries.iter().find(|e| e.id == observed.id).unwrap();
			assert_eq!(converted.txid, Some(observed.candidates[0].txid));
			assert_eq!(converted.conflicting_txids, observed.conflicting_txids);
			assert_eq!(converted.locked_rounds(), observed.locked_rounds);
			assert_eq!(converted.candidates(), observed.candidates);
			assert_eq!(converted.funding_channels()[0].channel_id, ChannelId([3; 32]));
			let signed_entry = entries.iter().find(|e| e.id == signed.id).unwrap();
			assert_eq!(signed_entry.txid, None);
			assert_eq!(signed_entry.funding_channels(), signed.funding_channels);
			assert_eq!(signed_entry.candidates(), signed.candidates);
			assert_eq!(signed_entry.locked_rounds(), signed.earlier_locked_rounds);
			let bytes = KVStore::read(store, PRIMARY, SECONDARY, &observed_key).await.unwrap();
			assert_eq!(decode_exact::<TrackedOnchainPayment>(&bytes).unwrap(), *converted);
		}
	}

	#[tokio::test]
	async fn rejects_corruption_before_rewriting_other_rows() {
		let store: &DynStore = &DynStoreWrapper(InMemoryStore::new());
		let legacy = legacy_splice(PaymentId([1; 32]));
		let key = legacy.id.encode_to_hex_str();
		let bytes = legacy.encode();
		KVStore::write(store, PRIMARY, SECONDARY, &key, bytes.clone()).await.unwrap();
		let other_id = PaymentId([2; 32]);
		let mut corrupt = legacy_splice(other_id).encode();
		corrupt.pop();
		KVStore::write(store, PRIMARY, SECONDARY, &other_id.encode_to_hex_str(), corrupt)
			.await
			.unwrap();
		assert_eq!(
			load_tracked_payments(store, &TestLogger::new()).await.unwrap_err().kind(),
			ErrorKind::InvalidData
		);
		assert_eq!(KVStore::read(store, PRIMARY, SECONDARY, &key).await.unwrap(), bytes);
	}
}
