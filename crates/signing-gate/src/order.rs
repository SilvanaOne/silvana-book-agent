//! A payment its owner ordered, as the caller of this crate verified it.

use agent_control::binding::TRANSFER_CHOICE;
use agent_control::{Amount, InstrumentRef, PartyId};
use rust_decimal::Decimal;
use tx_verifier::facts::{FlowKind, ValueFlow};
use tx_verifier::{Coverage, OperationExpectation};

use crate::record::PartyRecord;
use crate::recompute::TransactionSubject;

/// Longest time before its end that an order is taken, in seconds.
pub const MAX_ORDER_SECS: i64 = 900;
/// Oldest preparation of an ordered transaction, in seconds.
pub const MAX_PREPARED_AGE_SECS: i64 = 600;
/// How far a preparation may lie ahead of the signer's clock, in seconds.
pub const MAX_PREPARED_AHEAD_SECS: i64 = 120;
/// The memo the ledger service writes into a CC transfer that names none.
const CC_MEMO: &str = "cc-transfer";
const MICROS: i64 = 1_000_000;

/// What an ordered payment is made in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrderedAsset {
    Cc,
    Token(InstrumentRef),
}

/// What a caller of the crate has verified: who signed it, and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentOrder {
    pub id: [u8; 16],
    /// SHA-256 of the key that signed the order.
    pub signer_sha256: [u8; 32],
    pub receiver: PartyId,
    pub asset: OrderedAsset,
    pub amount: Amount,
    pub text: Option<String>,
    /// The order is not signed from this second on.
    pub until_unix: i64,
}

impl PaymentOrder {
    /// Whether `tx` is exactly this payment out of the record's party, in time; the error says
    /// what differs.
    pub(crate) fn check(&self, tx: &TransactionSubject, record: &PartyRecord, now_micros: i64) -> Result<(), &'static str> {
        self.check_time(tx.facts.prepared_at_micros, now_micros)?;
        let (admin, id) = match (&self.asset, &tx.expectation) {
            (OrderedAsset::Cc, OperationExpectation::TransferCc { .. }) => (record.cc.admin.as_str(), record.cc.id.as_str()),
            (OrderedAsset::Token(token), OperationExpectation::TransferCip56 { .. }) => (token.admin.as_str(), token.id.as_str()),
            _ => return Err("the transaction is no transfer of the ordered kind"),
        };
        if tx.verification.coverage != Coverage::Fields {
            return Err("the fields of the transfer were not checked");
        }
        let one_transfer = matches!(tx.facts.roots.as_slice(), [root] if root.choice == TRANSFER_CHOICE);
        if tx.facts.root_nodes != 1 || !one_transfer {
            return Err("the transaction does more than one transfer");
        }
        let holds = |flow: &ValueFlow| matches!(flow.kind, FlowKind::Holding | FlowKind::PendingTransfer);
        let mut paid: Option<Decimal> = None;
        for flow in tx.facts.outflows.iter().filter(|flow| !(holds(flow) && flow.to == record.party_id)) {
            if !holds(flow) || flow.to != self.receiver.as_str() {
                return Err("the transaction pays somebody the order does not name");
            }
            if flow.instrument_admin != admin || flow.instrument_id != id {
                return Err("the transaction pays in another instrument");
            }
            let sum = paid.unwrap_or(Decimal::ZERO).checked_add(flow.amount);
            paid = Some(sum.ok_or("the amounts of the transaction overflow")?);
        }
        if paid != Some(self.amount.as_decimal()) {
            return Err("the transaction pays another amount");
        }
        let memos: Vec<&str> = tx.facts.memos.iter().map(String::as_str).collect();
        let texts_match = match &self.text {
            Some(text) => memos == [text.as_str()],
            None => memos.is_empty() || (self.asset == OrderedAsset::Cc && memos == [CC_MEMO]),
        };
        if !texts_match {
            return Err("the transaction carries another text");
        }
        Ok(())
    }

    fn check_time(&self, prepared_at_micros: Option<i64>, now_micros: i64) -> Result<(), &'static str> {
        let left = self
            .until_unix
            .checked_mul(MICROS)
            .and_then(|until| until.checked_sub(now_micros))
            .ok_or("the order's time is out of range")?;
        if left <= 0 {
            return Err("the order is past its time");
        }
        if left > MAX_ORDER_SECS.saturating_mul(MICROS) {
            return Err("the order ends too far ahead");
        }
        let age = prepared_at_micros
            .and_then(|at| now_micros.checked_sub(at))
            .ok_or("the transaction names no preparation time")?;
        if age > MAX_PREPARED_AGE_SECS.saturating_mul(MICROS) || age < MAX_PREPARED_AHEAD_SECS.saturating_mul(-MICROS) {
            return Err("the transaction was not prepared lately");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::sample;
    use tx_verifier::facts::{ExerciseFact, TxFacts};
    use tx_verifier::{HashCheck, VerificationResult};

    const NOW: i64 = 1_800_000_000 * MICROS;

    fn root(choice: &str) -> ExerciseFact {
        ExerciseFact {
            template: "Splice.ExternalPartyAmuletRules:ExternalPartyAmuletRules".into(),
            choice: choice.into(),
            contract_id: "c1".into(),
        }
    }

    /// A CC transfer of 5 in two holdings, with change, and the order that is exactly it.
    fn paid(record: &PartyRecord) -> (TransactionSubject, PaymentOrder) {
        let receiver = format!("bob::1220{}", "a".repeat(64));
        let flow = |to: &str, amount: i64| ValueFlow {
            to: to.into(),
            instrument_admin: record.cc.admin.clone(),
            instrument_id: record.cc.id.clone(),
            amount: Decimal::from(amount),
            kind: FlowKind::Holding,
        };
        let expectation = serde_json::json!({ "TransferCc": {
            "sender_party": record.party_id, "receiver_party": receiver, "amount": "5", "command_id": "c"
        }});
        let tx = TransactionSubject {
            expectation: serde_json::from_value(expectation).unwrap(),
            verification: VerificationResult {
                accepted: true,
                computed_hash: [1; 32],
                summary: String::new(),
                warnings: Vec::new(),
                rejection_reason: None,
                refusal: None,
                burn_holding_cids: Vec::new(),
                hash_check: HashCheck::Match,
                coverage: Coverage::Fields,
                would_refuse: Vec::new(),
                packages: Default::default(),
            },
            facts: TxFacts {
                root_nodes: 1,
                roots: vec![root(TRANSFER_CHOICE)],
                outflows: vec![flow(&receiver, 2), flow(&record.party_id, 7), flow(&receiver, 3)],
                prepared_at_micros: Some(NOW),
                ..TxFacts::default()
            },
            transaction_id: "tx-1".into(),
            fees_json: None,
            packages: None,
        };
        let order = PaymentOrder {
            id: [1; 16],
            signer_sha256: sample::owner_key("alice"),
            receiver: PartyId::parse(&receiver).unwrap(),
            asset: OrderedAsset::Cc,
            amount: Amount::parse("5").unwrap(),
            text: None,
            until_unix: 1_800_000_600,
        };
        (tx, order)
    }

    #[test]
    fn an_order_is_one_checked_transfer_to_its_receiver() {
        let record = sample::record().unwrap();
        let (tx, order) = paid(&record);
        order.check(&tx, &record, NOW).unwrap();
        type Edit = fn(&mut TransactionSubject);
        let edits: [(&str, Edit); 11] = [
            ("unchecked fields", |tx| tx.verification.coverage = Coverage::Unverified),
            ("a second root that is no exercise", |tx| tx.facts.root_nodes = 2),
            ("a second exercise", |tx| tx.facts.roots.push(root(TRANSFER_CHOICE))),
            ("no root exercise", |tx| tx.facts.roots.clear()),
            ("another choice", |tx| tx.facts.roots = vec![root("TransferPreapproval_Send")]),
            ("a lock to the receiver", |tx| tx.facts.outflows[0].kind = FlowKind::Lock),
            ("a lock to the party", |tx| tx.facts.outflows[1].kind = FlowKind::Lock),
            ("one holding for somebody else", |tx| tx.facts.outflows[0].to = format!("eve::1220{}", "e".repeat(64))),
            ("one holding of another token", |tx| tx.facts.outflows[2].instrument_id = "OTHER".into()),
            ("two texts", |tx| tx.facts.memos = vec![CC_MEMO.into(), CC_MEMO.into()]),
            ("no preparation time", |tx| tx.facts.prepared_at_micros = None),
        ];
        for (what, edit) in edits {
            let (mut other, order) = paid(&record);
            edit(&mut other);
            assert!(order.check(&other, &record, NOW).is_err(), "{what}");
        }
        let (mut nothing, mut order) = paid(&record);
        nothing.facts.outflows.clear();
        order.amount = Amount::ZERO;
        assert!(order.check(&nothing, &record, NOW).is_err(), "a payment of nothing");
    }

    #[test]
    fn an_order_holds_for_its_time_and_a_late_preparation() {
        let record = sample::record().unwrap();
        for (until, prepared, holds) in [
            (600, 0, true),
            (900, 0, true),
            (901, 0, false),
            (1, 0, true),
            (0, 0, false),
            (600, -600 * MICROS, true),
            (600, -600 * MICROS - 1, false),
            (600, 120 * MICROS, true),
            (600, 120 * MICROS + 1, false),
        ] {
            let (mut tx, mut order) = paid(&record);
            order.until_unix = 1_800_000_000 + until;
            tx.facts.prepared_at_micros = Some(NOW + prepared);
            assert_eq!(order.check(&tx, &record, NOW).is_ok(), holds, "until {until} s, prepared {prepared} us");
        }
        for until in [i64::MAX, i64::MIN] {
            let (tx, mut order) = paid(&record);
            order.until_unix = until;
            assert!(order.check(&tx, &record, NOW).is_err());
        }
    }
}
