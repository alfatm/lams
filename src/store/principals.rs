//! Principals, their grants, and the check of every operation against them.

use serde::Serialize;
use sqlx::PgTransaction;
use uuid::Uuid;

use super::audit::{Event, record};
use super::{Store, project_by_id};
use crate::access::{Area, Caller, Level, new_token, token_hash};
use crate::{Error, Result, gate};

#[derive(Debug, Clone, Serialize)]
pub struct Principal {
    pub name: String,
    pub revoked: bool,
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    /// `all`, `global` or the id of a project.
    pub area: String,
    pub level: String,
}

impl Store {
    /// Acts as the principal the token belongs to.
    pub async fn sign_in(self, token: &str) -> Result<Self> {
        let known = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT id, name FROM principal WHERE token_hash = $1 AND revoked_at IS NULL",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?;
        let (id, name) = known.ok_or(Error::TokenRefused)?;
        Ok(self.acting_as(Caller::Principal { id, name }))
    }

    /// Returns the token. Nobody can read it later.
    pub async fn add_principal(&self, name: &str) -> Result<String> {
        let token = new_token();
        self.enroll(name, &token, None).await?;
        Ok(token)
    }

    /// Adds a principal whose token is kept already, together with its first grant.
    pub async fn enroll(&self, name: &str, token: &str, grant: Option<(Area, Level)>) -> Result<()> {
        self.require_owner("principal_add").await?;
        gate::check_name(name)?;
        let mut tx = self.pool.begin().await?;
        let added = sqlx::query(
            "INSERT INTO principal (id, name, token_hash) VALUES ($1, $2, $3) ON CONFLICT (name) DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(name)
        .bind(token_hash(token))
        .execute(&mut *tx)
        .await?;
        if added.rows_affected() == 0 {
            return Err(Error::invalid("name", "a principal with this name exists, also if it is revoked"));
        }
        record(&mut tx, &self.caller, Event { subject: Some(name.into()), ..Event::new("principal_add") }).await?;
        if let Some((area, level)) = grant {
            self.set_grant(&mut tx, name, area, Some(level)).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Replaces what was granted for this area; `None` takes it away.
    pub async fn grant(&self, name: &str, area: Area, level: Option<Level>) -> Result<()> {
        self.require_owner("grant").await?;
        let mut tx = self.pool.begin().await?;
        self.set_grant(&mut tx, name, area, level).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn set_grant(
        &self,
        tx: &mut PgTransaction<'_>,
        name: &str,
        area: Area,
        level: Option<Level>,
    ) -> Result<()> {
        let principal = lock_principal(tx, name).await?;
        if let Area::Project(id) = area {
            let known = project_by_id(tx, id).await?.is_some();
            // Another host may be the one that brings the project.
            let is_peer = is_peer(tx, principal).await?;
            if !known && !is_peer {
                return Err(Error::ProjectNotFound(id));
            }
        }
        sqlx::query("DELETE FROM access_grant WHERE principal_id = $1 AND area = $2")
            .bind(principal)
            .bind(area.key())
            .execute(&mut **tx)
            .await?;
        if let Some(level) = level {
            sqlx::query("INSERT INTO access_grant (principal_id, area, level) VALUES ($1, $2, $3)")
                .bind(principal)
                .bind(area.key())
                .bind(level.as_str())
                .execute(&mut **tx)
                .await?;
        }
        let level = level.map_or("none", Level::as_str);
        let subject = Some(format!("{name}: {level} on {}", area.key()));
        record(tx, &self.caller, Event { subject, ..Event::new("grant") }).await
    }

    /// The token stops working at once and for good.
    pub async fn revoke(&self, name: &str) -> Result<()> {
        self.require_owner("principal_revoke").await?;
        let mut tx = self.pool.begin().await?;
        let principal = lock_principal(&mut tx, name).await?;
        sqlx::query("UPDATE principal SET revoked_at = now() WHERE id = $1").bind(principal).execute(&mut *tx).await?;
        record(&mut tx, &self.caller, Event { subject: Some(name.into()), ..Event::new("principal_revoke") }).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn principals(&self) -> Result<Vec<Principal>> {
        self.require_owner("principal_list").await?;
        let principals = sqlx::query_as::<_, (Uuid, String, bool)>(
            "SELECT id, name, revoked_at IS NOT NULL FROM principal ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        let grants = sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT principal_id, area, level FROM access_grant ORDER BY principal_id, area",
        )
        .fetch_all(&self.pool)
        .await?;
        let of = |id: Uuid| {
            let own = grants.iter().filter(move |(principal, _, _)| *principal == id);
            own.map(|(_, area, level)| Grant { area: area.clone(), level: level.clone() }).collect()
        };
        Ok(principals.into_iter().map(|(id, name, revoked)| Principal { name, revoked, grants: of(id) }).collect())
    }

    pub(super) async fn require_owner(&self, action: &'static str) -> Result<()> {
        if matches!(self.caller, Caller::Owner { .. }) {
            return Ok(());
        }
        let error = Error::Forbidden { name: self.caller.name().into(), needs: "the owner".into() };
        Err(self.refused(Event::new(action), error).await)
    }

    pub(super) async fn require(&self, tx: &mut PgTransaction<'_>, area: Area, level: Level) -> Result<()> {
        let allowed = self.is_allowed(tx, area, level).await?;
        if allowed {
            return Ok(());
        }
        let needs = format!("a grant to {} on {}", level.as_str(), area.key());
        Err(Error::Forbidden { name: self.caller.name().into(), needs })
    }

    /// Asks the database each time, so that a revocation counts at once. The rights stay as they are until the
    /// transaction ends: whoever takes one away waits, and nothing is written with it afterwards.
    pub(super) async fn is_allowed(&self, tx: &mut PgTransaction<'_>, area: Area, level: Level) -> Result<bool> {
        let Some(id) = self.caller.id() else { return Ok(true) };
        // On its own: joined into the next statement, it would wait and then still see the grant of before.
        sqlx::query("SELECT 1 FROM principal WHERE id = $1 FOR SHARE").bind(id).execute(&mut **tx).await?;
        if let Caller::Peer { fingerprint, .. } = &self.caller {
            let same = sqlx::query("SELECT 1 FROM peer WHERE principal_id = $1 AND fingerprint = $2")
                .bind(id)
                .bind(fingerprint)
                .fetch_optional(&mut **tx)
                .await?;
            if same.is_none() {
                return Ok(false);
            }
        }
        let levels = sqlx::query_scalar::<_, String>(
            "SELECT g.level FROM access_grant g JOIN principal p ON p.id = g.principal_id \
             WHERE p.id = $1 AND p.revoked_at IS NULL AND g.area = ANY($2)",
        )
        .bind(id)
        .bind(vec![Area::ALL.to_owned(), area.key()])
        .fetch_all(&mut **tx)
        .await?;
        Ok(levels.iter().any(|granted| level == Level::Read || granted == Level::Write.as_str()))
    }
}

async fn is_peer(tx: &mut PgTransaction<'_>, principal: Uuid) -> Result<bool> {
    let is_peer = sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM peer WHERE principal_id = $1)")
        .bind(principal)
        .fetch_one(&mut **tx)
        .await?;
    Ok(is_peer)
}

async fn lock_principal(tx: &mut PgTransaction<'_>, name: &str) -> Result<Uuid> {
    let id = sqlx::query_scalar::<_, Uuid>("SELECT id FROM principal WHERE name = $1 FOR UPDATE")
        .bind(name)
        .fetch_optional(&mut **tx)
        .await?;
    id.ok_or_else(|| Error::invalid("name", "no principal has this name"))
}
