use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Actor, Entity, Error, Reader, Refused, Tx};

use super::store::outbox_change;

/// An outbound field edit and its provider value, oldest first when queried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdit {
    pub id: String,
    pub payload: Value,
    pub value: Value,
    pub running: bool,
}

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

    /// Reads pending and failed edits, including a running edit for actions taken while
    /// the worker is sending. A connector pulling its own fields will see no running edit.
    pub fn unsent_field_edits(&self, connector: &str, field: &RemoteField) -> Result<Vec<FieldEdit>, Error> {
        field_edits(&self.read(), connector, field)
    }

    /// Retires older edits to this field once a newer value has been accepted.
    pub fn supersede_field_edits(&mut self, field: &RemoteField, accepted: &str) -> Result<(), Refused> {
        let Actor::Connector { name } = self.actor else {
            return Err(Refused::NotAllowed("Only a connector can acknowledge a remote field".into()));
        };
        let result = self.tx.execute(
            "UPDATE outbox SET state = 'done', error = NULL
             WHERE connector = ?1 AND state = 'failed'
             AND rowid < (SELECT rowid FROM outbox WHERE id = ?2 AND connector = ?1)
             AND id IN (SELECT effect_id FROM outbox_fields WHERE entity_kind = ?3 AND entity_id = ?4 AND field = ?5)",
            params![name, accepted, field.entity_kind, field.entity_id, field.field],
        );
        match result {
            Ok(count) if count > 0 => outbox_change(self, accepted),
            Ok(_) => {}
            Err(error) => self.fail(error.into()),
        }
        Ok(())
    }

    /// Rebases the edit following one the user discarded. Both changes are in the same action.
    pub fn rebase_field_edit(&mut self, connector: &str, id: &str, payload: &Value) -> Result<(), Refused> {
        if !matches!(self.actor, Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the user changes queued edits".into()));
        }
        match self.tx.execute(
            "UPDATE outbox SET payload = ?3 WHERE id = ?1 AND connector = ?2 AND state IN ('pending', 'failed')",
            params![id, connector, payload.to_string()],
        ) {
            Ok(1) => Ok(()),
            Ok(_) => Err(Refused::NotAllowed("This change is already being sent".into())),
            Err(error) => {
                self.fail(error.into());
                Ok(())
            }
        }
    }

    /// Retires this connector's pending edits to a field while applying the
    /// pulled value. Put the authoritative value in the entity in the same
    /// action. A differing local value produces an override note.
    pub fn reconcile_remote_field(&mut self, field: &RemoteField, remote: &Value) -> Result<(), Refused> {
        let Actor::Connector { name } = self.actor else {
            return Err(Refused::NotAllowed("Only a connector can reconcile a remote field".into()));
        };
        match self.unsent_field_edits(name, field) {
            Ok(edits) => {
                for FieldEdit { id, value: local, .. } in edits {
                    let state = if local == *remote { "done" } else { "overridden" };
                    if let Err(error) =
                        self.tx.execute("UPDATE outbox SET state = ?2, error = NULL WHERE id = ?1", params![id, state])
                    {
                        self.fail(error.into());
                        break;
                    }
                    outbox_change(self, &id);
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

fn field_edits(read: &Reader<'_>, connector: &str, field: &RemoteField) -> Result<Vec<FieldEdit>, Error> {
    let mut statement = read.conn.prepare(
        "SELECT o.id, o.payload, f.value, o.state FROM outbox_fields f JOIN outbox o ON o.id = f.effect_id
         WHERE o.connector = ?1 AND o.state IN ('pending', 'failed', 'running')
           AND f.entity_kind = ?2 AND f.entity_id = ?3 AND f.field = ?4
         ORDER BY o.rowid",
    )?;
    let rows = statement.query_map(params![connector, field.entity_kind, field.entity_id, field.field], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
    })?;
    rows.map(|row| {
        let (id, payload, value, state) = row?;
        let parse =
            |json| serde_json::from_str(json).map_err(|error| Error::Corrupt(format!("outbox field {id}: {error}")));
        Ok(FieldEdit { payload: parse(&payload)?, value: parse(&value)?, id, running: state == "running" })
    })
    .collect()
}
