use std::cell::Cell;

use rusqlite::{OptionalExtension as _, params};

use crate::{Action, Actor, Change, Effect, Error, Op, Reader, Refused, Tx};

use super::{ConnectorState, Schedule, Trigger};

/// A change still in the outbox, including a failure requiring the user's attention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsent {
    pub effect: Effect,
    pub error: Option<String>,
    pub failed: bool,
    pub running: bool,
}

impl Unsent {
    /// Kind published for outbox changes.
    pub const KIND: &str = "outbox";
}

pub(crate) fn outbox_change(tx: &mut Tx<'_>, id: &str) {
    tx.changes.push(Change { kind: Unsent::KIND, id: id.to_owned(), op: Op::Put });
}

fn unsent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, String, Option<String>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
}

fn decode_unsent(connector: &str, row: (String, String, String, String, Option<String>)) -> Result<Unsent, Error> {
    let (id, kind, payload, state, error) = row;
    let payload = serde_json::from_str(&payload).map_err(|err| Error::Corrupt(format!("outbox effect {id}: {err}")))?;
    Ok(Unsent {
        effect: Effect { id, kind, payload, connector: connector.to_owned() },
        error,
        failed: state == "failed",
        running: state == "running",
    })
}

impl Tx<'_> {
    /// Retry after a failure, preserving the effect's original identity and order.
    pub fn retry_unsent(&mut self, connector: &str, id: &str) -> Result<(), Refused> {
        self.change_unsent(
            connector,
            id,
            "UPDATE outbox SET state = 'pending', attempts = 0, next_at = 0, error = NULL
             WHERE connector = ?1 AND id = ?2 AND state = 'failed'",
        )
    }

    /// Retire an unsent edit. The caller restores the affected domain value in this action.
    pub fn discard_unsent(&mut self, connector: &str, id: &str) -> Result<(), Refused> {
        self.change_unsent(
            connector,
            id,
            "UPDATE outbox SET state = 'discarded', error = NULL
             WHERE connector = ?1 AND id = ?2 AND state IN ('pending', 'failed')",
        )
    }

    /// Retires an unsent effect its own domain action made moot (a delete undone before it was sent),
    /// whoever acts. Does nothing when it's running or gone: the caller then queues the opposite.
    pub fn cancel_unsent(&mut self, connector: &str, id: &str) -> bool {
        match self.tx.execute(
            "UPDATE outbox SET state = 'discarded', error = NULL
             WHERE connector = ?1 AND id = ?2 AND state IN ('pending', 'failed')",
            params![connector, id],
        ) {
            Ok(1) => {
                outbox_change(self, id);
                true
            }
            Ok(_) => false,
            Err(error) => {
                self.fail(error.into());
                false
            }
        }
    }

    fn change_unsent(&mut self, connector: &str, id: &str, sql: &str) -> Result<(), Refused> {
        if !matches!(self.actor, Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the user manages the outbox".into()));
        }
        match self.tx.execute(sql, params![connector, id]) {
            Ok(1) => outbox_change(self, id),
            Ok(_) => return Err(Refused::NotAllowed("This change is no longer waiting".into())),
            Err(error) => self.fail(error.into()),
        }
        Ok(())
    }
}

impl Reader<'_> {
    /// A connector's unsent effects, in queue order.
    pub fn unsent(&self, connector: &str) -> Result<Vec<Unsent>, Error> {
        let mut statement = self.conn.prepare(
            "SELECT id, kind, payload, state, error FROM outbox
             WHERE connector = ?1 AND state IN ('pending', 'failed', 'running') ORDER BY rowid",
        )?;
        let rows = statement.query_map([connector], unsent_row)?;
        rows.map(|row| decode_unsent(connector, row?)).collect()
    }

    /// One effect if it is still unsent.
    pub fn unsent_effect(&self, connector: &str, id: &str) -> Result<Option<Unsent>, Error> {
        self.conn
            .query_row(
                "SELECT id, kind, payload, state, error FROM outbox
             WHERE connector = ?1 AND id = ?2 AND state IN ('pending', 'failed', 'running')",
                params![connector, id],
                unsent_row,
            )
            .optional()?
            .map(|row| decode_unsent(connector, row))
            .transpose()
    }

    /// Persisted status snapshots for all known connectors, by name.
    pub fn connector_states(&self) -> Result<Vec<ConnectorState>, Error> {
        let mut statement = self.conn.prepare("SELECT name, state FROM connectors ORDER BY name")?;
        let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (name, state) = row?;
            parse_state(&name, &state)
        })
        .collect()
    }

    pub(super) fn connector_state(&self, name: &str) -> Result<Option<ConnectorState>, Error> {
        let state: Option<String> =
            self.conn.query_row("SELECT state FROM connectors WHERE name = ?1", [name], |row| row.get(0)).optional()?;
        state.map(|state| parse_state(name, &state)).transpose()
    }

    pub(super) fn outbox_head(&self, connector: &str) -> Result<Option<Queued>, Error> {
        let row = self
            .conn
            .query_row(
                "SELECT id, kind, payload, attempts, next_at
             FROM outbox WHERE connector = ?1 AND state = 'pending' ORDER BY rowid LIMIT 1",
                [connector],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(id, kind, json, attempts, next_at)| {
            let payload =
                serde_json::from_str(&json).map_err(|error| Error::Corrupt(format!("outbox effect {id}: {error}")))?;
            Ok(Queued { effect: Effect { id, connector: connector.to_owned(), kind, payload }, attempts, next_at })
        })
        .transpose()
    }

    pub(super) fn matches_trigger(
        &self,
        commit: &crate::Changes,
        schedule: &Schedule,
        own_actor: &Actor,
    ) -> Result<bool, Error> {
        let change_matches = schedule.triggers.iter().any(|trigger| match trigger {
            Trigger::Change(kind) => commit.touches(kind),
            Trigger::Action(_) => false,
        });
        if !change_matches && !schedule.triggers.iter().any(|trigger| matches!(trigger, Trigger::Action(_))) {
            return Ok(false);
        }
        let action: Option<(String, String)> = self
            .conn
            .query_row("SELECT name, actor FROM actions WHERE seq = ?1", [commit.seq], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        // Pruned since (a commit heard long ago): it triggers nothing now.
        let Some((name, actor)) = action else { return Ok(false) };
        let actor: Actor = serde_json::from_str(&actor)
            .map_err(|error| Error::Corrupt(format!("actor for action {}: {error}", commit.seq)))?;
        Ok(actor != *own_actor
            && (change_matches
                || schedule
                    .triggers
                    .iter()
                    .any(|trigger| matches!(trigger, Trigger::Action(action) if *action == name))))
    }
}

fn parse_state(name: &str, state: &str) -> Result<ConnectorState, Error> {
    serde_json::from_str(state).map_err(|error| Error::Corrupt(format!("connector {name}: {error}")))
}

pub(super) struct SaveState<'a>(pub &'a ConnectorState);

impl Action for SaveState<'_> {
    fn name(&self) -> &'static str {
        "sync.state"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let state = self.0;
        let result = serde_json::to_string(state).map_err(|error| Error::Corrupt(error.to_string())).and_then(|json| {
            Ok(tx.tx.execute(
                "INSERT INTO connectors (name, state) VALUES (?1, ?2)
                 ON CONFLICT (name) DO UPDATE SET state = excluded.state",
                params![state.name, json],
            )?)
        });
        match result {
            Ok(_) => tx.changes.push(Change { kind: ConnectorState::KIND, id: state.name.clone(), op: Op::Put }),
            Err(error) => tx.fail(error),
        }
        Ok(())
    }
}

pub(super) struct Queued {
    pub effect: Effect,
    pub attempts: u32,
    pub next_at: i64,
}

pub(super) enum OutboxAction<'a> {
    Recover(&'a str),
    Apply { effect: &'a Effect, action: &'a dyn Action },
    Take { id: &'a str, taken: &'a Cell<bool> },
    Finish { id: &'a str, state: &'static str, attempts: u32, next_at: i64, connector: &'a ConnectorState },
}

impl Action for OutboxAction<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Recover(_) => "sync.recover",
            Self::Apply { action, .. } => action.name(),
            Self::Take { .. } => "sync.take",
            Self::Finish { .. } => "sync.finish",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let result = match *self {
            Self::Recover(connector) => tx
                .tx
                .execute("UPDATE outbox SET state = 'pending' WHERE connector = ?1 AND state = 'running'", [connector]),
            Self::Take { id, taken } => tx
                .tx
                .execute("UPDATE outbox SET state = 'running' WHERE id = ?1 AND state = 'pending'", [id])
                .inspect(|count| taken.set(*count == 1)),
            Self::Apply { effect, action } => {
                match tx.tx.execute(
                    "UPDATE outbox SET state = 'done', attempts = attempts + 1, error = NULL
                     WHERE id = ?1 AND connector = ?2 AND state = 'running'",
                    params![effect.id, effect.connector],
                ) {
                    Ok(1) => {
                        action.apply(tx)?;
                        outbox_change(tx, &effect.id);
                    }
                    Ok(_) => {}
                    Err(error) => tx.fail(error.into()),
                }
                return Ok(());
            }
            Self::Finish { id, state, attempts, next_at, connector } => {
                SaveState(connector).apply(tx)?;
                let error = match &connector.status {
                    super::ConnectorStatus::Error { message } => Some(message),
                    _ => None,
                };
                tx.tx.execute(
                    "UPDATE outbox SET state = ?2, attempts = ?3, next_at = ?4,
                     error = CASE WHEN ?2 = 'pending' THEN COALESCE(?5, error) ELSE ?5 END
                     WHERE id = ?1 AND state = 'running'",
                    params![id, state, attempts, next_at, error],
                )
            }
        };
        match result {
            Ok(1) => match self {
                Self::Take { id, .. } | Self::Finish { id, .. } => outbox_change(tx, id),
                _ => {}
            },
            Ok(_) => {}
            Err(error) => tx.fail(error.into()),
        }
        Ok(())
    }
}
