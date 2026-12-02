use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Actor, Entity, Error, Refused, Tx};

/// A field this connector owns remotely. The domain still decides how to
/// validate and write it into its typed entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteField {
    pub entity_kind: String,
    pub entity_id: String,
    pub field: String,
}

impl RemoteField {
    pub fn new<T: Entity>(id: impl Into<String>, field: impl Into<String>) -> Self {
        Self { entity_kind: T::KIND.to_owned(), entity_id: id.into(), field: field.into() }
    }
}

/// A pending local field edit that a connector replaced with a remote value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideNote {
    pub effect_id: String,
    pub connector: String,
    pub target: RemoteField,
    pub local: Value,
    pub remote: Value,
    /// Unix seconds.
    pub at: i64,
}

impl Entity for OverrideNote {
    const KIND: &'static str = "overridden";

    fn id(&self) -> String {
        self.effect_id.clone()
    }
}

impl Tx<'_> {
    /// Queues an outbound edit to one remote-owned field. Use one effect for
    /// each independently reconciled field so a pull can retire it on its own.
    pub fn sync_field_effect(&mut self, connector: &str, kind: &str, payload: Value, field: RemoteField, value: Value) {
        self.fields.push((self.effects.len(), field, value));
        self.effect(connector, kind, payload);
    }

    /// Retires this connector's pending edits to a field while applying the
    /// pulled value. Put the authoritative value in the entity in the same
    /// action. A differing local value produces an override note.
    pub fn reconcile_remote_field(&mut self, field: &RemoteField, remote: &Value) -> Result<(), Refused> {
        let Actor::Connector { name } = self.actor else {
            return Err(Refused::NotAllowed("Only a connector can reconcile a remote field".into()));
        };
        match pending(self, name, field) {
            Ok(edits) => {
                for (id, local) in edits {
                    let state = if local == *remote { "done" } else { "overridden" };
                    if let Err(error) =
                        self.tx.execute("UPDATE outbox SET state = ?2, error = NULL WHERE id = ?1", params![id, state])
                    {
                        self.fail(error.into());
                        break;
                    }
                    if state == "overridden" {
                        self.put(&OverrideNote {
                            effect_id: id,
                            connector: name.clone(),
                            target: field.clone(),
                            local,
                            remote: remote.clone(),
                            at: self.now(),
                        });
                    }
                }
            }
            Err(error) => self.fail(error),
        }
        Ok(())
    }
}

fn pending(tx: &Tx<'_>, connector: &str, field: &RemoteField) -> Result<Vec<(String, Value)>, Error> {
    let mut statement = tx.tx.prepare(
        "SELECT o.id, f.value FROM outbox_fields f JOIN outbox o ON o.id = f.effect_id
         WHERE o.connector = ?1 AND o.state = 'pending'
           AND f.entity_kind = ?2 AND f.entity_id = ?3 AND f.field = ?4
         ORDER BY o.rowid",
    )?;
    let rows = statement.query_map(params![connector, field.entity_kind, field.entity_id, field.field], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (id, value) = row?;
        let value =
            serde_json::from_str(&value).map_err(|error| Error::Corrupt(format!("outbox field {id}: {error}")))?;
        Ok((id, value))
    })
    .collect()
}
