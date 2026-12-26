use crate::db;
use crate::types::*;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::collections::HashSet;
use std::path::Path;
use uuid::Uuid;

/// The main engine driving T-minus coordination.
pub struct Engine {
    conn: Connection,
}

impl Engine {
    /// Create a new engine with SQLite storage at the given path.
    pub fn new(db_path: &Path) -> Result<Self, TMinusError> {
        let conn = db::init_db(db_path)?;
        Ok(Engine { conn })
    }

    /// Create an in-memory engine (for testing).
    pub fn in_memory() -> Result<Self, TMinusError> {
        let conn = db::init_db(Path::new(":memory:"))?;
        Ok(Engine { conn })
    }

    // ── Events ──────────────────────────────────────────────

    /// Schedule a new event.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_event(
        &mut self,
        kind: EventKind,
        scheduled_at: DateTime<Utc>,
        t_minus: Duration,
        organizer: AgentId,
        attendees: Vec<AgentId>,
        quorum: usize,
        payload: serde_json::Value,
    ) -> Result<TMinusEvent, TMinusError> {
        if t_minus.subsec_nanos() != 0 || scheduled_at.checked_sub_signed(t_minus).is_none() {
            return Err(TMinusError::InvalidInput(
                "t_minus must be whole seconds and leave a representable fire time".into(),
            ));
        }
        let distinct: HashSet<&str> = attendees.iter().map(|a| a.0.as_str()).collect();
        if distinct.len() != attendees.len() {
            return Err(TMinusError::InvalidInput(
                "an attendee is listed twice".into(),
            ));
        }
        if quorum > attendees.len() {
            return Err(TMinusError::InvalidInput(format!(
                "quorum {quorum} can never be reached by {} attendees",
                attendees.len()
            )));
        }
        let event = TMinusEvent {
            id: Uuid::new_v4(),
            kind,
            scheduled_at,
            t_minus,
            organizer: organizer.clone(),
            attendees: attendees
                .into_iter()
                .map(|a| (a, ResponseStatus::Pending))
                .collect(),
            quorum,
            payload,
        };
        db::insert_event(&self.conn, &event)?;
        Ok(event)
    }

    /// Record that an attendee is ready.
    pub fn confirm(
        &mut self,
        event_id: Uuid,
        agent_id: &AgentId,
    ) -> Result<TMinusEvent, TMinusError> {
        self.respond(event_id, agent_id, ResponseStatus::Confirmed)
    }

    /// Record that an attendee needs more time. If quorum is missing when the
    /// event is due, the next tick moves it later by the longest request.
    pub fn defer(
        &mut self,
        event_id: Uuid,
        agent_id: &AgentId,
        duration: Duration,
    ) -> Result<TMinusEvent, TMinusError> {
        if duration <= Duration::zero() {
            return Err(TMinusError::InvalidInput("a delay must be positive".into()));
        }
        self.respond(event_id, agent_id, ResponseStatus::Deferred(duration))
    }

    fn respond(
        &mut self,
        event_id: Uuid,
        agent_id: &AgentId,
        response: ResponseStatus,
    ) -> Result<TMinusEvent, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut event = open_event(&tx, event_id)?;
        if let ResponseStatus::Deferred(d) = response {
            if event.scheduled_at.checked_add_signed(d).is_none() {
                return Err(TMinusError::InvalidInput("delay too long".into()));
            }
        }
        let attendee = event
            .attendees
            .iter_mut()
            .find(|(a, _)| a == agent_id)
            .ok_or(TMinusError::NotAttendee(agent_id.clone(), event_id))?;
        if attendee.1 == ResponseStatus::Missed {
            return Err(TMinusError::Closed(event_id));
        }
        attendee.1 = response;
        db::insert_event(&tx, &event)?;
        tx.commit()?;
        Ok(event)
    }

    /// Mark everyone who has not answered as missed. That is final for them.
    pub fn mark_missed(&mut self, event_id: Uuid) -> Result<TMinusEvent, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut event = open_event(&tx, event_id)?;
        for (_, status) in event.attendees.iter_mut() {
            if matches!(status, ResponseStatus::Pending) {
                *status = ResponseStatus::Missed;
            }
        }
        db::insert_event(&tx, &event)?;
        tx.commit()?;
        Ok(event)
    }

    /// How an event ended, or `None` if it is still open or unknown.
    pub fn outcome(&self, event_id: Uuid) -> Result<Option<Outcome>, TMinusError> {
        db::load_outcome(&self.conn, event_id)
    }

    /// Get all events.
    pub fn list_events(&self) -> Result<Vec<TMinusEvent>, TMinusError> {
        db::load_events(&self.conn)
    }

    /// Get a specific event.
    pub fn get_event(&self, id: Uuid) -> Result<Option<TMinusEvent>, TMinusError> {
        let events = db::load_events(&self.conn)?;
        Ok(events.into_iter().find(|e| e.id == id))
    }

    /// Remove a fired/missed event.
    pub fn remove_event(&mut self, id: Uuid) -> Result<bool, TMinusError> {
        db::delete_event(&self.conn, id)
    }

    // ── Campaigns ───────────────────────────────────────────

    /// Create a new campaign.
    pub fn create_campaign(&mut self, name: String) -> Result<Campaign, TMinusError> {
        let campaign = Campaign::new(name);
        db::insert_campaign(&self.conn, &campaign)?;
        Ok(campaign)
    }

    pub fn campaign_add_event(
        &mut self,
        campaign_id: Uuid,
        event_id: Uuid,
    ) -> Result<Campaign, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut campaign = db::load_campaign(&tx, campaign_id)?
            .ok_or(TMinusError::CampaignNotFound(campaign_id))?;
        open_event(&tx, event_id)?;
        if !campaign.events.contains(&event_id) {
            campaign.events.push(event_id);
        }
        db::insert_campaign(&tx, &campaign)?;
        tx.commit()?;
        Ok(campaign)
    }

    /// Make `to` depend on `from`: `to` cannot fire before `from` has fired.
    pub fn campaign_link(
        &mut self,
        campaign_id: Uuid,
        from: Uuid,
        to: Uuid,
    ) -> Result<Campaign, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut campaign = db::load_campaign(&tx, campaign_id)?
            .ok_or(TMinusError::CampaignNotFound(campaign_id))?;

        for id in [from, to] {
            if !campaign.events.contains(&id) {
                return Err(TMinusError::InvalidInput(format!(
                    "event {id} not in campaign"
                )));
            }
        }
        if !campaign.dependencies.contains(&(from, to)) {
            campaign.dependencies.push((from, to));
        }

        // Ticks honour the dependencies of every campaign together, so a cycle
        // across campaigns must be refused too.
        let mut all = Campaign::new(String::new());
        for c in db::load_campaigns(&tx)? {
            all.events.extend(c.events);
            all.dependencies.extend(c.dependencies);
        }
        all.dependencies.push((from, to));
        all.events.sort_unstable();
        all.events.dedup();
        if all.execution_order().is_err() {
            return Err(TMinusError::DependencyCycle(vec![from, to]));
        }

        db::insert_campaign(&tx, &campaign)?;
        tx.commit()?;
        Ok(campaign)
    }

    /// Get campaign execution order (topological sort).
    pub fn campaign_execution_order(&self, campaign_id: Uuid) -> Result<Vec<Uuid>, TMinusError> {
        let campaign = db::load_campaign(&self.conn, campaign_id)?
            .ok_or(TMinusError::CampaignNotFound(campaign_id))?;
        campaign
            .execution_order()
            .map_err(TMinusError::DependencyCycle)
    }

    /// List all campaigns.
    pub fn list_campaigns(&self) -> Result<Vec<Campaign>, TMinusError> {
        db::load_campaigns(&self.conn)
    }

    /// Get a specific campaign.
    pub fn get_campaign(&self, id: Uuid) -> Result<Option<Campaign>, TMinusError> {
        db::load_campaign(&self.conn, id)
    }

    // ── Tick ────────────────────────────────────────────────

    /// Fire or miss every event that is due. Each event ends once.
    ///
    /// An event that depends on another waits until that one has fired, and is
    /// missed if that one was missed or removed.
    pub fn tick(&mut self, now: DateTime<Utc>) -> Result<TickResult, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut events = db::load_events(&tx)?;
        events.sort_by_key(|e| (e.fire_time(), e.id));
        let dependencies: Vec<(Uuid, Uuid)> = db::load_campaigns(&tx)?
            .into_iter()
            .flat_map(|c| c.dependencies)
            .collect();
        let mut open: HashSet<Uuid> = events.iter().map(|e| e.id).collect();
        let mut put_off = HashSet::new();
        let mut tick = TickResult {
            fired: Vec::new(),
            missed: Vec::new(),
        };

        loop {
            let mut progressed = false;
            for event in &mut events {
                if !open.contains(&event.id)
                    || put_off.contains(&event.id)
                    || now < event.fire_time()
                {
                    continue;
                }
                let mut waiting = false;
                let mut blocked = false;
                for (from, _) in dependencies.iter().filter(|(_, to)| *to == event.id) {
                    if open.contains(from) {
                        waiting = true;
                    } else if db::load_outcome(&tx, *from)? != Some(Outcome::Fired) {
                        blocked = true;
                    }
                }
                let outcome = if blocked {
                    Outcome::Missed
                } else if waiting {
                    continue;
                } else if event.has_quorum() {
                    Outcome::Fired
                } else if put_back(event)? {
                    db::insert_event(&tx, event)?;
                    put_off.insert(event.id);
                    continue;
                } else {
                    Outcome::Missed
                };
                db::close_event(&tx, event.id, outcome)?;
                open.remove(&event.id);
                progressed = true;
                match outcome {
                    Outcome::Fired => tick.fired.push(event.id),
                    Outcome::Missed => tick.missed.push(event.id),
                }
            }
            if !progressed {
                break;
            }
        }

        tx.commit()?;
        Ok(tick)
    }

    /// Move a deferred event later now, without waiting for it to be due.
    /// Returns `None` when nobody has asked for a delay.
    pub fn apply_deferral_cascade(
        &mut self,
        event_id: Uuid,
    ) -> Result<Option<TMinusEvent>, TMinusError> {
        let tx = write(&mut self.conn)?;
        let mut event = open_event(&tx, event_id)?;
        if !put_back(&mut event)? {
            return Ok(None);
        }
        db::insert_event(&tx, &event)?;
        tx.commit()?;
        Ok(Some(event))
    }
}

/// A transaction that holds the write lock from its first read.
fn write(conn: &mut Connection) -> Result<Transaction<'_>, TMinusError> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
}

fn open_event(conn: &Connection, id: Uuid) -> Result<TMinusEvent, TMinusError> {
    match db::load_events(conn)?.into_iter().find(|e| e.id == id) {
        Some(event) => Ok(event),
        None if db::load_outcome(conn, id)?.is_some() => Err(TMinusError::Closed(id)),
        None => Err(TMinusError::EventNotFound(id)),
    }
}

/// Apply the longest requested delay and ask those who deferred again.
fn put_back(event: &mut TMinusEvent) -> Result<bool, TMinusError> {
    let delay = event
        .attendees
        .iter()
        .filter_map(|(_, s)| match s {
            ResponseStatus::Deferred(d) => Some(*d),
            _ => None,
        })
        .max();
    let Some(delay) = delay else {
        return Ok(false);
    };
    event.scheduled_at = event
        .scheduled_at
        .checked_add_signed(delay)
        .ok_or_else(|| TMinusError::InvalidInput("delay too long".into()))?;
    for (_, status) in event.attendees.iter_mut() {
        if matches!(status, ResponseStatus::Deferred(_)) {
            *status = ResponseStatus::Pending;
        }
    }
    Ok(true)
}
