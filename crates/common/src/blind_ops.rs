//! Blind writes: field operations that a transaction records instead of a
//! value. The committer applies them, in commit order, to the latest committed
//! revision of the document, so the writing transaction never has to read the
//! document and concurrent blind writers never conflict over it.
//!
//! Two operations are supported, both on top-level, non-system fields:
//!
//! - [`FieldOp::Stamp`] sets the field to the transaction's commit timestamp
//!   (an `Int64`). Commits apply in timestamp order, so the field behaves as a
//!   max-register.
//! - [`FieldOp::Add`] adds a numeric delta. A missing field counts as zero of
//!   the delta's type. An existing value must have the delta's type.
//!
//! Applying an operation can only fail when the field holds something the
//! operation can't combine with (wrong type, `Int64` overflow). The
//! transaction checks this eagerly against its snapshot; if the committer then
//! finds that a concurrent write made the operation invalid, it fails the
//! commit with a retriable conflict instead of writing anything.

use std::collections::BTreeMap;

use anyhow::Context;
use errors::ErrorMetadata;
use value::{
    ConvexValue,
    FieldName,
    PendingValue,
};

/// A numeric operand of [`FieldOp::Add`].
#[derive(Clone, Copy, Debug)]
pub enum NumericDelta {
    Int64(i64),
    Float64(f64),
}

/// Floats compare by bit pattern, like `ConvexValue`'s total order, so that
/// write sets (which contain deltas) can be compared for equality.
impl PartialEq for NumericDelta {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::Float64(a), Self::Float64(b)) => a.to_bits() == b.to_bits(),
            (Self::Int64(_), Self::Float64(_)) | (Self::Float64(_), Self::Int64(_)) => false,
        }
    }
}

impl Eq for NumericDelta {}

impl NumericDelta {
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Int64(_) => "int64",
            Self::Float64(_) => "float64",
        }
    }

    pub fn value_type(&self) -> BlindValueType {
        match self {
            Self::Int64(_) => BlindValueType::Int64,
            Self::Float64(_) => BlindValueType::Float64,
        }
    }

    fn checked_add(self, other: Self, field: &FieldName) -> anyhow::Result<Self> {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => {
                a.checked_add(b)
                    .map(Self::Int64)
                    .context(ErrorMetadata::bad_request(
                        "BlindAddOverflow",
                        format!("db.add on field \"{field}\" overflows int64 ({a} + {b})"),
                    ))
            },
            (Self::Float64(a), Self::Float64(b)) => Ok(Self::Float64(a + b)),
            (current @ Self::Int64(_), delta @ Self::Float64(_))
            | (current @ Self::Float64(_), delta @ Self::Int64(_)) => {
                Err(type_mismatch(field, delta, current.type_name()))
            },
        }
    }
}

impl From<NumericDelta> for ConvexValue {
    fn from(delta: NumericDelta) -> Self {
        match delta {
            NumericDelta::Int64(n) => ConvexValue::Int64(n),
            NumericDelta::Float64(n) => ConvexValue::Float64(n),
        }
    }
}

impl TryFrom<ConvexValue> for NumericDelta {
    type Error = anyhow::Error;

    fn try_from(value: ConvexValue) -> anyhow::Result<Self> {
        match value {
            ConvexValue::Int64(n) => Ok(Self::Int64(n)),
            ConvexValue::Float64(n) => Ok(Self::Float64(n)),
            other => anyhow::bail!(ErrorMetadata::bad_request(
                "InvalidBlindAddDelta",
                format!(
                    "db.add expects a number or bigint delta, but got a {}",
                    other.type_name()
                ),
            )),
        }
    }
}

/// The type a field holds after a blind operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlindValueType {
    Int64,
    Float64,
}

/// One blind operation on a top-level field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldOp {
    /// Set the field to the transaction's commit timestamp.
    Stamp,
    /// Add to the field, which must be missing or hold the delta's type.
    Add(NumericDelta),
}

impl FieldOp {
    /// The JS API that records this operation, for error messages.
    pub fn api_name(&self) -> &'static str {
        match self {
            Self::Stamp => "db.stamp",
            Self::Add(_) => "db.add",
        }
    }

    pub fn value_type(&self) -> BlindValueType {
        match self {
            Self::Stamp => BlindValueType::Int64,
            Self::Add(delta) => delta.value_type(),
        }
    }

    /// Apply this operation to `field` of a document body's fields.
    pub fn apply_to_fields(
        &self,
        fields: &mut BTreeMap<FieldName, PendingValue>,
        field: &FieldName,
    ) -> anyhow::Result<()> {
        let new_value = match self {
            // An unresolved commit timestamp: the existing mechanism resolves
            // it when the commit timestamp is assigned.
            Self::Stamp => PendingValue::CommitTs,
            Self::Add(delta) => {
                let current = match fields.get(field) {
                    // A missing field counts as zero.
                    None => None,
                    Some(PendingValue::Concrete(ConvexValue::Int64(n))) => {
                        Some(NumericDelta::Int64(*n))
                    },
                    Some(PendingValue::Concrete(ConvexValue::Float64(n))) => {
                        Some(NumericDelta::Float64(*n))
                    },
                    Some(PendingValue::CommitTs) => anyhow::bail!(ErrorMetadata::bad_request(
                        "BlindAddToCommitTs",
                        format!(
                            "db.add can't add to field \"{field}\": it holds this transaction's \
                             commit timestamp, which is unknown until the transaction commits"
                        ),
                    )),
                    Some(PendingValue::Concrete(other)) => {
                        return Err(type_mismatch(field, *delta, other.type_name()));
                    },
                    Some(PendingValue::Object { .. }) => {
                        return Err(type_mismatch(field, *delta, "object"));
                    },
                    Some(PendingValue::Array { .. }) => {
                        return Err(type_mismatch(field, *delta, "array"));
                    },
                };
                let sum = match current {
                    None => *delta,
                    Some(current) => current.checked_add(*delta, field)?,
                };
                PendingValue::Concrete(sum.into())
            },
        };
        fields.insert(field.clone(), new_value);
        Ok(())
    }
}

fn type_mismatch(field: &FieldName, delta: NumericDelta, found: &str) -> anyhow::Error {
    ErrorMetadata::bad_request(
        "BlindAddTypeMismatch",
        format!(
            "db.add with a {} delta requires field \"{field}\" to be missing or a {}, but it is a \
             {found}",
            delta.type_name(),
            delta.type_name(),
        ),
    )
    .into()
}

/// The blind operations a transaction has recorded for one document, at most
/// one per field. Operations on the same field combine as if applied in
/// order: deltas add up, and a stamp overrides any earlier operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlindOps(BTreeMap<FieldName, FieldOp>);

impl BlindOps {
    pub fn new(field: FieldName, op: FieldOp) -> Self {
        Self(BTreeMap::from([(field, op)]))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&FieldName, &FieldOp)> {
        self.0.iter()
    }

    /// Record `op` on `field`, after the operations already recorded.
    pub fn push(&mut self, field: FieldName, op: FieldOp) -> anyhow::Result<()> {
        let combined = match (self.0.get(&field), op) {
            (None, op) => op,
            // A stamp overwrites whatever the field held.
            (Some(_), FieldOp::Stamp) => FieldOp::Stamp,
            (Some(FieldOp::Add(a)), FieldOp::Add(b)) => FieldOp::Add(a.checked_add(b, &field)?),
            // The sum would be "commit timestamp + delta", which can't be
            // represented before the commit timestamp is known.
            (Some(FieldOp::Stamp), FieldOp::Add(_)) => {
                anyhow::bail!(ErrorMetadata::bad_request(
                    "BlindAddAfterStamp",
                    format!(
                        "db.add can't add to field \"{field}\" after db.stamp set it in the same \
                         transaction"
                    ),
                ))
            },
        };
        self.0.insert(field, combined);
        Ok(())
    }

    /// Apply every operation to a document body (including its system
    /// fields).
    pub fn apply(&self, body: PendingValue) -> anyhow::Result<PendingValue> {
        let mut fields = body.into_object_fields()?;
        for (field, op) in &self.0 {
            op.apply_to_fields(&mut fields, field)?;
        }
        PendingValue::object(fields)
    }
}

impl FromIterator<(FieldName, FieldOp)> for BlindOps {
    /// Collects without combining: each field should appear once.
    fn from_iter<T: IntoIterator<Item = (FieldName, FieldOp)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use value::{
        obj,
        ConvexValue,
        FieldName,
        PendingValue,
    };

    use super::{
        BlindOps,
        FieldOp,
        NumericDelta,
    };

    fn field(name: &str) -> FieldName {
        name.parse().unwrap()
    }

    fn body(value: anyhow::Result<value::ConvexObject>) -> PendingValue {
        PendingValue::Concrete(ConvexValue::Object(value.unwrap()))
    }

    #[test]
    fn test_add_combines_and_applies() -> anyhow::Result<()> {
        let mut ops = BlindOps::new(field("count"), FieldOp::Add(NumericDelta::Int64(2)));
        ops.push(field("count"), FieldOp::Add(NumericDelta::Int64(3)))?;
        assert_eq!(
            ops,
            BlindOps::new(field("count"), FieldOp::Add(NumericDelta::Int64(5)))
        );
        let applied = ops.apply(body(obj!("count" => ConvexValue::Int64(10))))?;
        assert_eq!(applied, body(obj!("count" => ConvexValue::Int64(15))));
        Ok(())
    }

    #[test]
    fn test_add_to_missing_field_starts_at_zero() -> anyhow::Result<()> {
        let ops = BlindOps::new(field("score"), FieldOp::Add(NumericDelta::Float64(1.5)));
        let applied = ops.apply(body(obj!("other" => "x")))?;
        assert_eq!(applied, body(obj!("other" => "x", "score" => ConvexValue::Float64(1.5))));
        Ok(())
    }

    #[test]
    fn test_add_type_mismatch() -> anyhow::Result<()> {
        let ops = BlindOps::new(field("count"), FieldOp::Add(NumericDelta::Int64(1)));
        assert!(ops.apply(body(obj!("count" => ConvexValue::Float64(1.0)))).is_err());
        assert!(ops.apply(body(obj!("count" => "one"))).is_err());
        let mut ops = BlindOps::new(field("count"), FieldOp::Add(NumericDelta::Int64(1)));
        assert!(ops
            .push(field("count"), FieldOp::Add(NumericDelta::Float64(1.0)))
            .is_err());
        Ok(())
    }

    #[test]
    fn test_add_overflow() -> anyhow::Result<()> {
        let ops = BlindOps::new(field("count"), FieldOp::Add(NumericDelta::Int64(1)));
        assert!(ops.apply(body(obj!("count" => ConvexValue::Int64(i64::MAX)))).is_err());
        Ok(())
    }

    #[test]
    fn test_stamp() -> anyhow::Result<()> {
        let mut ops = BlindOps::new(field("changedAt"), FieldOp::Add(NumericDelta::Int64(1)));
        // A stamp overrides an earlier add, and is idempotent.
        ops.push(field("changedAt"), FieldOp::Stamp)?;
        ops.push(field("changedAt"), FieldOp::Stamp)?;
        assert_eq!(ops, BlindOps::new(field("changedAt"), FieldOp::Stamp));
        // Adding after a stamp is rejected.
        assert!(ops
            .push(field("changedAt"), FieldOp::Add(NumericDelta::Int64(1)))
            .is_err());

        let applied = ops.apply(body(obj!("changedAt" => ConvexValue::Int64(5), "name" => "a")))?;
        assert!(applied.is_pending());
        assert_eq!(
            applied.resolve(42)?.into_owned(),
            ConvexValue::Object(obj!("changedAt" => ConvexValue::Int64(42), "name" => "a")?)
        );
        Ok(())
    }
}
