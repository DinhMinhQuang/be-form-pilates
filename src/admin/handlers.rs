use argon2::{
    Argon2, PasswordHasher,
    password_hash::{SaltString, rand_core::OsRng},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    auth::{AuthAdmin, issue_magic_link, normalize_phone},
    booking::service,
    domain::BookingChannel,
    error::AppError,
    pagination::{self, Page},
    state::AppState,
};

const MAX_SESSION_DURATION: Duration = Duration::hours(2);

#[derive(Deserialize)]
pub struct CreateSessionInput {
    branch_id: Uuid,
    class_type_id: Uuid,
    trainer_id: Uuid,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    capacity: Option<i32>,
}

pub async fn create_session(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Json(input): Json<CreateSessionInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    if input.end_at <= input.start_at || input.end_at - input.start_at > MAX_SESSION_DURATION {
        return Err(AppError::InvalidInput("invalid_session_time"));
    }
    let config: Option<(i32,)> = sqlx::query_as(
        r#"SELECT ct.default_capacity
           FROM branch_class_type bct JOIN class_type ct ON ct.id = bct.class_type_id
           WHERE bct.branch_id = $1 AND bct.class_type_id = $2 AND bct.enabled"#,
    )
    .bind(input.branch_id)
    .bind(input.class_type_id)
    .fetch_optional(&state.pool)
    .await?;
    let (default_capacity,) =
        config.ok_or(AppError::InvalidInput("class_not_available_at_branch"))?;
    let capacity = input.capacity.unwrap_or(default_capacity);
    if !(1..=6).contains(&capacity) {
        return Err(AppError::InvalidInput("invalid_capacity"));
    }
    let trainer_ok: (bool,) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM app_user WHERE id = $1 AND role = 'trainer' AND status = 'active')",
    ).bind(input.trainer_id).fetch_one(&state.pool).await?;
    if !trainer_ok.0 {
        return Err(AppError::InvalidInput("invalid_trainer"));
    }
    let overlap: (bool,) = sqlx::query_as(
        r#"SELECT EXISTS(SELECT 1 FROM class_session WHERE trainer_id = $1 AND status = 'scheduled'
           AND start_at < $3 AND end_at > $2)"#,
    )
    .bind(input.trainer_id)
    .bind(input.start_at)
    .bind(input.end_at)
    .fetch_one(&state.pool)
    .await?;
    if overlap.0 {
        return Err(AppError::InvalidInput("trainer_schedule_conflict"));
    }
    let (id,): (Uuid,) = sqlx::query_as(
        r#"INSERT INTO class_session
             (branch_id, class_type_id, trainer_id, start_at, end_at, capacity, created_by)
           VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id"#,
    )
    .bind(input.branch_id)
    .bind(input.class_type_id)
    .bind(input.trainer_id)
    .bind(input.start_at)
    .bind(input.end_at)
    .bind(capacity)
    .bind(admin.0)
    .fetch_one(&state.pool)
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"session_id": id})),
    ))
}

#[derive(Deserialize)]
pub struct SessionQuery {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    branch_id: Option<Uuid>,
    trainer_id: Option<Uuid>,
    status: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
pub struct AdminSessionView {
    id: Uuid,
    branch_id: Uuid,
    branch_name: String,
    class_type_id: Uuid,
    class_name: String,
    trainer_id: Option<Uuid>,
    trainer_name: Option<String>,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    capacity: i32,
    booked_count: i32,
    status: String,
}

#[derive(Serialize, Deserialize)]
struct SessionCursor {
    start_at: DateTime<Utc>,
    id: Uuid,
}

pub async fn sessions(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Page<AdminSessionView>>, AppError> {
    let from = query.from.unwrap_or_else(|| Utc::now() - Duration::days(7));
    let to = query.to.unwrap_or(from + Duration::days(62));
    if to <= from || to - from > Duration::days(190) {
        return Err(AppError::InvalidInput("invalid_schedule_range"));
    }
    if query
        .status
        .as_deref()
        .is_some_and(|v| !matches!(v, "scheduled" | "cancelled" | "completed"))
    {
        return Err(AppError::InvalidInput("invalid_session_status"));
    }
    let limit = pagination::clamp_limit(query.limit);
    let cursor = pagination::decode_cursor::<SessionCursor>(query.cursor.as_deref());

    let rows: Vec<(
        Uuid,
        Uuid,
        String,
        Uuid,
        String,
        Option<Uuid>,
        Option<String>,
        DateTime<Utc>,
        DateTime<Utc>,
        i32,
        i32,
        String,
    )> = sqlx::query_as(
        r#"WITH sess AS (
               SELECT cs.id, cs.branch_id, cs.class_type_id, cs.trainer_id,
                      cs.start_at, cs.end_at, cs.capacity, cs.booked_count,
                      CASE WHEN cs.status = 'scheduled' AND cs.end_at < now()
                           THEN 'completed' ELSE cs.status END AS status
               FROM class_session cs
           )
           SELECT sess.id, br.id, br.name, ct.id, ct.name, trainer.id, trainer.full_name,
                  sess.start_at, sess.end_at, sess.capacity, sess.booked_count, sess.status
           FROM sess
           JOIN branch br ON br.id = sess.branch_id
           JOIN class_type ct ON ct.id = sess.class_type_id
           LEFT JOIN app_user trainer ON trainer.id = sess.trainer_id
           WHERE sess.start_at >= $1 AND sess.start_at < $2
             AND ($3::uuid IS NULL OR sess.branch_id = $3)
             AND ($4::uuid IS NULL OR sess.trainer_id = $4)
             AND ($5::text IS NULL OR sess.status = $5)
             AND ($6::timestamptz IS NULL OR (sess.start_at, sess.id) < ($6, $7))
           ORDER BY sess.start_at DESC, sess.id DESC
           LIMIT $8"#,
    )
    .bind(from)
    .bind(to)
    .bind(query.branch_id)
    .bind(query.trainer_id)
    .bind(query.status)
    .bind(cursor.as_ref().map(|c| c.start_at))
    .bind(cursor.as_ref().map(|c| c.id))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;

    let items: Vec<AdminSessionView> = rows
        .into_iter()
        .map(|r| AdminSessionView {
            id: r.0,
            branch_id: r.1,
            branch_name: r.2,
            class_type_id: r.3,
            class_name: r.4,
            trainer_id: r.5,
            trainer_name: r.6,
            start_at: r.7,
            end_at: r.8,
            capacity: r.9,
            booked_count: r.10,
            status: r.11,
        })
        .collect();

    Ok(Json(pagination::paginate(items, limit, |s| {
        SessionCursor {
            start_at: s.start_at,
            id: s.id,
        }
    })))
}

#[derive(Deserialize)]
pub struct UpdateSessionInput {
    branch_id: Option<Uuid>,
    class_type_id: Option<Uuid>,
    trainer_id: Option<Uuid>,
    start_at: Option<DateTime<Utc>>,
    end_at: Option<DateTime<Utc>>,
    capacity: Option<i32>,
    status: Option<String>,
}

pub async fn update_session(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateSessionInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input
        .status
        .as_deref()
        .is_some_and(|v| !matches!(v, "scheduled" | "cancelled" | "completed"))
    {
        return Err(AppError::InvalidInput("invalid_session_status"));
    }
    let current: Option<(Uuid, Uuid, Option<Uuid>, DateTime<Utc>, DateTime<Utc>, i32, i32)> =
        sqlx::query_as(
            "SELECT branch_id, class_type_id, trainer_id, start_at, end_at, capacity, booked_count FROM class_session WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let (branch_id, class_type_id, trainer_id, start_at, end_at, capacity, booked_count) =
        current.ok_or(AppError::SessionNotFound)?;

    let next_branch = input.branch_id.unwrap_or(branch_id);
    let next_class_type = input.class_type_id.unwrap_or(class_type_id);
    let next_trainer = input.trainer_id.or(trainer_id);
    let next_start = input.start_at.unwrap_or(start_at);
    let next_end = input.end_at.unwrap_or(end_at);
    let next_capacity = input.capacity.unwrap_or(capacity);
    if next_end <= next_start
        || next_end - next_start > MAX_SESSION_DURATION
        || next_capacity < booked_count
        || !(1..=6).contains(&next_capacity)
    {
        return Err(AppError::InvalidInput("invalid_session_update"));
    }
    let available: (bool,) = sqlx::query_as(
        r#"SELECT EXISTS(SELECT 1 FROM branch_class_type
           WHERE branch_id = $1 AND class_type_id = $2 AND enabled)"#,
    )
    .bind(next_branch)
    .bind(next_class_type)
    .fetch_one(&state.pool)
    .await?;
    if !available.0 {
        return Err(AppError::InvalidInput("class_not_available_at_branch"));
    }
    if let Some(trainer_id) = next_trainer {
        let trainer_ok: (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM app_user WHERE id = $1 AND role = 'trainer' AND status = 'active')",
        )
        .bind(trainer_id)
        .fetch_one(&state.pool)
        .await?;
        if !trainer_ok.0 {
            return Err(AppError::InvalidInput("invalid_trainer"));
        }
        let overlap: (bool,) = sqlx::query_as(
            r#"SELECT EXISTS(SELECT 1 FROM class_session
               WHERE id <> $1 AND trainer_id = $2 AND status = 'scheduled'
                 AND start_at < $4 AND end_at > $3)"#,
        )
        .bind(id)
        .bind(trainer_id)
        .bind(next_start)
        .bind(next_end)
        .fetch_one(&state.pool)
        .await?;
        if overlap.0 {
            return Err(AppError::Conflict);
        }
    }

    let result = sqlx::query(
        r#"UPDATE class_session
           SET branch_id = $2, class_type_id = $3, trainer_id = $4,
               start_at = $5, end_at = $6, capacity = $7,
               status = COALESCE($8, status)
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(next_branch)
    .bind(next_class_type)
    .bind(next_trainer)
    .bind(next_start)
    .bind(next_end)
    .bind(next_capacity)
    .bind(input.status)
    .execute(&state.pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::SessionNotFound);
    }
    Ok(Json(serde_json::json!({"updated": true})))
}

#[derive(Deserialize, Default)]
pub struct CancelSessionInput {
    reason: Option<String>,
}

pub async fn cancel_session(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path(id): Path<Uuid>,
    input: Option<Json<CancelSessionInput>>,
) -> Result<Json<serde_json::Value>, AppError> {
    let reason = input
        .and_then(|b| b.reason.clone())
        .unwrap_or_else(|| "session_cancelled".to_string());
    let mut tx = state.pool.begin().await?;
    let result = sqlx::query(
        "UPDATE class_session SET status = 'cancelled', booked_count = 0 WHERE id = $1 AND status = 'scheduled'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::SessionNotFound);
    }

    let bookings: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, student_id, credit_lot_id FROM booking WHERE session_id = $1 AND status = 'booked' FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    for (booking_id, student_id, lot_id) in &bookings {
        let (balance_after,): (i32,) = sqlx::query_as(
            "UPDATE credit_lot SET sessions_remaining = sessions_remaining + 1 WHERE id = $1 RETURNING sessions_remaining",
        )
        .bind(lot_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            r#"INSERT INTO credit_ledger
               (student_id, lot_id, booking_id, delta, balance_after, reason, actor_id)
               VALUES ($1, $2, $3, 1, $4, 'session_cancelled_refund', $5)"#,
        )
        .bind(student_id)
        .bind(lot_id)
        .bind(booking_id)
        .bind(balance_after)
        .bind(admin.0)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE booking SET status = 'cancelled_refunded', cancelled_at = now(), cancellation_reason = $2 WHERE session_id = $1 AND status = 'booked'",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(
        serde_json::json!({"cancelled": true, "refunded_bookings": bookings.len()}),
    ))
}

#[derive(Deserialize)]
pub struct CreateTrainerInput {
    full_name: String,
    email: String,
    phone: Option<String>,
    password: String,
}

#[derive(Deserialize)]
pub struct StaffQuery {
    status: Option<String>,
    q: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
pub struct TrainerView {
    id: Uuid,
    full_name: String,
    email: Option<String>,
    phone: Option<String>,
    status: String,
    last_login_at: Option<DateTime<Utc>>,
}

pub async fn trainers(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Query(query): Query<StaffQuery>,
) -> Result<Json<Page<TrainerView>>, AppError> {
    if query
        .status
        .as_deref()
        .is_some_and(|v| v != "active" && v != "disabled")
    {
        return Err(AppError::InvalidInput("invalid_status"));
    }
    let limit = pagination::clamp_limit(query.limit);
    let cursor = pagination::decode_cursor::<NameCursor>(query.cursor.as_deref());
    let like = query.q.as_ref().map(|q| format!("%{}%", q.trim()));

    let rows: Vec<(
        Uuid,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<DateTime<Utc>>,
    )> = sqlx::query_as(
        r#"SELECT u.id, u.full_name, u.email, u.phone, u.status, sc.last_login_at
               FROM app_user u
               LEFT JOIN staff_credential sc ON sc.user_id = u.id
               WHERE u.role = 'trainer'
                 AND ($1::text IS NULL OR u.status = $1)
                 AND ($2::text IS NULL OR u.full_name ILIKE $2 OR u.phone ILIKE $2)
                 AND ($3::text IS NULL OR (u.full_name, u.id) > ($3, $4))
               ORDER BY u.full_name, u.id
               LIMIT $5"#,
    )
    .bind(query.status)
    .bind(&like)
    .bind(cursor.as_ref().map(|c| c.full_name.clone()))
    .bind(cursor.as_ref().map(|c| c.id))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let items: Vec<TrainerView> = rows
        .into_iter()
        .map(|r| TrainerView {
            id: r.0,
            full_name: r.1,
            email: r.2,
            phone: r.3,
            status: r.4,
            last_login_at: r.5,
        })
        .collect();

    Ok(Json(pagination::paginate(items, limit, |t| NameCursor {
        full_name: t.full_name.clone(),
        id: t.id,
    })))
}

pub async fn create_trainer(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Json(input): Json<CreateTrainerInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    if input.password.len() < 10 {
        return Err(AppError::InvalidInput("password_too_short"));
    }
    let hash = hash_password(&input.password)?;
    let mut tx = state.pool.begin().await?;
    let user = sqlx::query_as::<_, (Uuid,)>(
        "INSERT INTO app_user (role, email, phone, full_name) VALUES ('trainer', lower($1), $2, $3) RETURNING id",
    ).bind(input.email.trim()).bind(input.phone.map(|v| normalize_phone(&v))).bind(input.full_name.trim())
        .fetch_one(&mut *tx).await.map_err(map_unique)?;
    sqlx::query("INSERT INTO staff_credential (user_id, password_hash) VALUES ($1, $2)")
        .bind(user.0)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"trainer_id": user.0})),
    ))
}

#[derive(Deserialize)]
pub struct UpdateTrainerInput {
    full_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    status: Option<String>,
}

pub async fn update_trainer(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateTrainerInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input
        .status
        .as_deref()
        .is_some_and(|v| v != "active" && v != "disabled")
    {
        return Err(AppError::InvalidInput("invalid_status"));
    }
    let mut tx = state.pool.begin().await?;
    let result = sqlx::query(
        r#"UPDATE app_user SET full_name = COALESCE($2, full_name), email = COALESCE(lower($3), email),
           phone = COALESCE($4, phone), status = COALESCE($5, status), updated_at = now()
           WHERE id = $1 AND role = 'trainer'"#,
    ).bind(id).bind(input.full_name).bind(input.email)
        .bind(input.phone.map(|v| normalize_phone(&v))).bind(input.status)
        .execute(&mut *tx).await.map_err(map_unique)?;
    if result.rows_affected() == 0 {
        return Err(AppError::BookingNotFound);
    }
    if let Some(password) = input.password {
        if password.len() < 10 {
            return Err(AppError::InvalidInput("password_too_short"));
        }
        sqlx::query("UPDATE staff_credential SET password_hash = $2 WHERE user_id = $1")
            .bind(id)
            .bind(hash_password(&password)?)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({"updated": true})))
}

pub async fn delete_trainer(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let result = sqlx::query("UPDATE app_user SET status = 'disabled', updated_at = now() WHERE id = $1 AND role = 'trainer'")
        .bind(id).execute(&state.pool).await?;
    if result.rows_affected() == 0 {
        return Err(AppError::BookingNotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct StudentQuery {
    q: Option<String>,
    status: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
pub struct StudentView {
    id: Uuid,
    student_code: String,
    full_name: String,
    email: Option<String>,
    phone: Option<String>,
    status: String,
    credits: i64,
}

#[derive(Serialize, Deserialize)]
struct NameCursor {
    full_name: String,
    id: Uuid,
}

pub async fn students(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Query(query): Query<StudentQuery>,
) -> Result<Json<Page<StudentView>>, AppError> {
    if query
        .status
        .as_deref()
        .is_some_and(|v| v != "active" && v != "disabled")
    {
        return Err(AppError::InvalidInput("invalid_status"));
    }
    let limit = pagination::clamp_limit(query.limit);
    let cursor = pagination::decode_cursor::<NameCursor>(query.cursor.as_deref());
    let like = query.q.as_ref().map(|q| format!("%{}%", q.trim()));

    let rows: Vec<(Uuid, String, Option<String>, Option<String>, String, i64, String)> = sqlx::query_as(
        r#"SELECT u.id, u.full_name, u.email, u.phone, u.status, COALESCE(SUM(cl.sessions_remaining), 0)::bigint, u.student_code
           FROM app_user u LEFT JOIN credit_lot cl ON cl.student_id = u.id AND cl.status = 'active'
           WHERE u.role = 'student'
             AND ($1::text IS NULL OR u.status = $1)
             AND ($2::text IS NULL OR u.full_name ILIKE $2 OR u.phone ILIKE $2 OR u.student_code ILIKE $2)
             AND ($3::text IS NULL OR (u.full_name, u.id) > ($3, $4))
           GROUP BY u.id
           ORDER BY u.full_name, u.id
           LIMIT $5"#,
    )
    .bind(query.status)
    .bind(&like)
    .bind(cursor.as_ref().map(|c| c.full_name.clone()))
    .bind(cursor.as_ref().map(|c| c.id))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let items: Vec<StudentView> = rows
        .into_iter()
        .map(|r| StudentView {
            id: r.0,
            student_code: r.6,
            full_name: r.1,
            email: r.2,
            phone: r.3,
            status: r.4,
            credits: r.5,
        })
        .collect();

    Ok(Json(pagination::paginate(items, limit, |s| NameCursor {
        full_name: s.full_name.clone(),
        id: s.id,
    })))
}

#[derive(Deserialize)]
pub struct CreateStudentInput {
    full_name: String,
    email: Option<String>,
    phone: Option<String>,
    notes: Option<String>,
}

pub async fn create_student(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Json(input): Json<CreateStudentInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let email = input
        .email
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty());
    let phone = input
        .phone
        .map(|v| normalize_phone(&v))
        .filter(|v| !v.is_empty());
    let mut tx = state.pool.begin().await?;
    let (id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO app_user (role, email, phone, full_name) VALUES ('student', $1, $2, $3) RETURNING id",
    )
    .bind(email)
    .bind(phone)
    .bind(input.full_name.trim())
    .fetch_one(&mut *tx)
    .await
    .map_err(map_unique)?;
    sqlx::query("INSERT INTO student_profile (user_id, notes) VALUES ($1, $2)")
        .bind(id)
        .bind(input.notes)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"student_id": id})),
    ))
}

const MAGIC_LINK_COOLDOWN_SECS: f64 = 60.0;

#[derive(Serialize)]
pub struct EmailOutboxView {
    id: Uuid,
    status: String,
}

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MagicLinkChannel {
    #[default]
    Email,
    Zalo,
}

#[derive(Default, Deserialize)]
pub struct MagicLinkDelivery {
    #[serde(default)]
    channel: MagicLinkChannel,
}

pub async fn send_magic_link(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(student_id): Path<Uuid>,
    Query(delivery): Query<MagicLinkDelivery>,
) -> Result<Json<EmailOutboxView>, AppError> {
    let zalo = delivery.channel == MagicLinkChannel::Zalo;
    if zalo && !crate::zns::template_enabled("magic_link") {
        return Err(AppError::InvalidInput("zns_not_configured"));
    }
    let mut tx = state.pool.begin().await?;
    // Serialize sends for this student, including simultaneous admin requests.
    let (email, phone, name, student_code): (Option<String>, Option<String>, String, String) =
        sqlx::query_as("SELECT email, phone, full_name, student_code FROM app_user WHERE id = $1 AND role = 'student' AND status = 'active' FOR UPDATE")
            .bind(student_id).fetch_optional(&mut *tx).await?
            .ok_or(AppError::BookingNotFound)?;
    let recipient = if zalo { phone } else { email }
        .filter(|value| !value.trim().is_empty())
        .ok_or(AppError::InvalidInput(if zalo {
            "student_has_no_phone"
        } else {
            "student_has_no_email"
        }))?;
    if zalo {
        crate::zns::normalize_phone(&recipient)
            .map_err(|_| AppError::InvalidInput("invalid_phone"))?;
        if name.trim().is_empty() {
            return Err(AppError::InvalidInput("student_has_no_name"));
        }
    }
    // Table names are fixed by the enum, never supplied by a caller.
    let table = if zalo { "sms_outbox" } else { "email_outbox" };
    let recently_sent: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM {table} WHERE recipient = $1 AND template = 'magic_link' AND created_at > now() - make_interval(secs => $2))"
    )).bind(&recipient).bind(MAGIC_LINK_COOLDOWN_SECS).fetch_one(&mut *tx).await?;
    if recently_sent {
        return Err(AppError::RateLimited("magic_link_rate_limited"));
    }
    if zalo {
        let daily_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sms_outbox WHERE recipient = $1 AND template = 'magic_link' AND created_at > now() - interval '24 hours'"
        ).bind(&recipient).fetch_one(&mut *tx).await?;
        if daily_count >= 5 {
            return Err(AppError::RateLimited("zns_daily_limit"));
        }
    }
    let token = issue_magic_link(&mut tx, student_id).await?;
    let base_url = std::env::var("MAGIC_LINK_BASE_URL")
        .unwrap_or_else(|_| "http://localhost:3000/magic".to_owned());
    let payload = if zalo {
        serde_json::json!({"login_token": token, "name": name, "student_code": student_code})
    } else {
        serde_json::json!({"url": format!("{base_url}?token={token}"), "login_token": token, "name": name, "student_code": student_code})
    };
    let outbox_id: Uuid = sqlx::query_scalar(&format!(
        "INSERT INTO {table} (recipient, template, payload) VALUES ($1, 'magic_link', $2) RETURNING id"
    )).bind(recipient)
        .bind(payload)
        .fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(EmailOutboxView {
        id: outbox_id,
        status: "pending".to_owned(),
    }))
}

pub async fn zns_outbox_status(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
) -> Result<Json<EmailOutboxView>, AppError> {
    let status: String = sqlx::query_scalar("SELECT status FROM sms_outbox WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or(AppError::SessionNotFound)?;
    Ok(Json(EmailOutboxView { id, status }))
}

pub async fn email_outbox_status(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
) -> Result<Json<EmailOutboxView>, AppError> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM email_outbox WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?;
    let status = status.ok_or(AppError::SessionNotFound)?;
    Ok(Json(EmailOutboxView { id, status }))
}

#[derive(Serialize)]
pub struct CreditLotView {
    id: Uuid,
    package_id: Uuid,
    package_name: String,
    sessions_total: i32,
    sessions_remaining: i32,
    activated_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    status: String,
    branch_id: Option<Uuid>,
    branch_name: Option<String>,
    class_type_ids: Vec<Uuid>,
}

#[derive(Serialize)]
pub struct StudentDetail {
    id: Uuid,
    student_code: String,
    full_name: String,
    email: Option<String>,
    phone: Option<String>,
    status: String,
    notes: Option<String>,
    credits: i64,
    credit_lots: Vec<CreditLotView>,
}

pub async fn student_detail(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
) -> Result<Json<StudentDetail>, AppError> {
    let row: Option<(
        Uuid,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        i64,
        String,
    )> = sqlx::query_as(
        r#"SELECT u.id, u.full_name, u.email, u.phone, u.status, sp.notes,
                      COALESCE(SUM(cl.sessions_remaining), 0)::bigint, u.student_code
               FROM app_user u
               LEFT JOIN student_profile sp ON sp.user_id = u.id
               LEFT JOIN credit_lot cl ON cl.student_id = u.id AND cl.status = 'active'
               WHERE u.id = $1 AND u.role = 'student'
               GROUP BY u.id, sp.notes"#,
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let r = row.ok_or(AppError::BookingNotFound)?;

    let lot_rows: Vec<(
        Uuid,
        Uuid,
        String,
        i32,
        i32,
        DateTime<Utc>,
        DateTime<Utc>,
        String,
        Option<Uuid>,
        Option<String>,
        Vec<Uuid>,
    )> = sqlx::query_as(
        r#"SELECT cl.id, cp.id, cp.name, cl.sessions_total, cl.sessions_remaining,
                  cl.activated_at, cl.expires_at, cl.status, cl.branch_id, br.name,
                  COALESCE(
                      (SELECT array_agg(pct.class_type_id) FROM package_class_type pct
                       WHERE pct.package_id = cp.id),
                      '{}'
                  )
           FROM credit_lot cl
           JOIN course_package cp ON cp.id = cl.package_id
           LEFT JOIN branch br ON br.id = cl.branch_id
           WHERE cl.student_id = $1
           ORDER BY cl.expires_at"#,
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(StudentDetail {
        id: r.0,
        student_code: r.7,
        full_name: r.1,
        email: r.2,
        phone: r.3,
        status: r.4,
        notes: r.5,
        credits: r.6,
        credit_lots: lot_rows
            .into_iter()
            .map(|l| CreditLotView {
                id: l.0,
                package_id: l.1,
                package_name: l.2,
                sessions_total: l.3,
                sessions_remaining: l.4,
                activated_at: l.5,
                expires_at: l.6,
                status: l.7,
                branch_id: l.8,
                branch_name: l.9,
                class_type_ids: l.10,
            })
            .collect(),
    }))
}

#[derive(Deserialize)]
pub struct UpdateStudentInput {
    full_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    status: Option<String>,
    notes: Option<String>,
}

pub async fn update_student(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateStudentInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input
        .status
        .as_deref()
        .is_some_and(|v| v != "active" && v != "disabled")
    {
        return Err(AppError::InvalidInput("invalid_status"));
    }
    let mut tx = state.pool.begin().await?;
    let result = sqlx::query(
        r#"UPDATE app_user
           SET full_name = COALESCE($2, full_name),
               email = COALESCE(lower($3), email),
               phone = COALESCE($4, phone),
               status = COALESCE($5, status),
               updated_at = now()
           WHERE id = $1 AND role = 'student'"#,
    )
    .bind(id)
    .bind(input.full_name.map(|v| v.trim().to_owned()))
    .bind(input.email.map(|v| v.trim().to_lowercase()))
    .bind(input.phone.map(|v| normalize_phone(&v)))
    .bind(input.status)
    .execute(&mut *tx)
    .await
    .map_err(map_unique)?;
    if result.rows_affected() == 0 {
        return Err(AppError::BookingNotFound);
    }
    if let Some(notes) = input.notes {
        sqlx::query(
            r#"INSERT INTO student_profile (user_id, notes) VALUES ($1, $2)
               ON CONFLICT (user_id) DO UPDATE SET notes = EXCLUDED.notes"#,
        )
        .bind(id)
        .bind(notes)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({"updated": true})))
}

#[derive(Deserialize)]
pub struct BookingQuery {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    student_id: Option<Uuid>,
    session_id: Option<Uuid>,
    status: Option<String>,
    q: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
pub struct AdminBookingView {
    id: Uuid,
    session_id: Uuid,
    student_id: Uuid,
    student_name: String,
    student_phone: Option<String>,
    branch_name: String,
    class_name: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    status: String,
    channel: String,
    booked_at: DateTime<Utc>,
    cancellation_reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct BookedAtCursor {
    booked_at: DateTime<Utc>,
    id: Uuid,
}

pub async fn bookings(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Query(query): Query<BookingQuery>,
) -> Result<Json<Page<AdminBookingView>>, AppError> {
    let from = query
        .from
        .unwrap_or_else(|| Utc::now() - Duration::days(31));
    let to = query.to.unwrap_or(from + Duration::days(93));
    if to <= from || to - from > Duration::days(190) {
        return Err(AppError::InvalidInput("invalid_booking_range"));
    }
    let limit = pagination::clamp_limit(query.limit);
    let cursor = pagination::decode_cursor::<BookedAtCursor>(query.cursor.as_deref());
    let like = query.q.as_ref().map(|q| format!("%{}%", q.trim()));

    let rows: Vec<(
        Uuid,
        Uuid,
        Uuid,
        String,
        Option<String>,
        String,
        String,
        DateTime<Utc>,
        DateTime<Utc>,
        String,
        String,
        DateTime<Utc>,
        Option<String>,
    )> = sqlx::query_as(
        r#"SELECT bk.id, cs.id, u.id, u.full_name, u.phone, br.name, ct.name,
                  cs.start_at, cs.end_at, bk.status, bk.channel, bk.booked_at, bk.cancellation_reason
           FROM booking bk
           JOIN app_user u ON u.id = bk.student_id
           JOIN class_session cs ON cs.id = bk.session_id
           JOIN branch br ON br.id = cs.branch_id
           JOIN class_type ct ON ct.id = cs.class_type_id
           WHERE cs.start_at >= $1 AND cs.start_at < $2
             AND ($3::uuid IS NULL OR bk.student_id = $3)
             AND ($4::uuid IS NULL OR bk.session_id = $4)
             AND ($5::text IS NULL OR bk.status = $5)
             AND ($6::text IS NULL OR u.full_name ILIKE $6 OR u.phone ILIKE $6)
             AND ($7::timestamptz IS NULL OR (bk.booked_at, bk.id) < ($7, $8))
           ORDER BY bk.booked_at DESC, bk.id DESC
           LIMIT $9"#,
    )
    .bind(from)
    .bind(to)
    .bind(query.student_id)
    .bind(query.session_id)
    .bind(query.status)
    .bind(&like)
    .bind(cursor.as_ref().map(|c| c.booked_at))
    .bind(cursor.as_ref().map(|c| c.id))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let items: Vec<AdminBookingView> = rows
        .into_iter()
        .map(|r| AdminBookingView {
            id: r.0,
            session_id: r.1,
            student_id: r.2,
            student_name: r.3,
            student_phone: r.4,
            branch_name: r.5,
            class_name: r.6,
            start_at: r.7,
            end_at: r.8,
            status: r.9,
            channel: r.10,
            booked_at: r.11,
            cancellation_reason: r.12,
        })
        .collect();

    Ok(Json(pagination::paginate(items, limit, |b| {
        BookedAtCursor {
            booked_at: b.booked_at,
            id: b.id,
        }
    })))
}

pub async fn book_for_student(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path((student_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let id = service::book_class(
        &state.pool,
        student_id,
        session_id,
        admin.0,
        BookingChannel::Admin,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"booking_id": id})),
    ))
}

pub async fn book_attended_for_student(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path((student_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let booking_id =
        service::admin_book_attended(&state.pool, student_id, session_id, admin.0).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"booking_id": booking_id})),
    ))
}

#[derive(Deserialize)]
pub struct AdminCancelInput {
    #[serde(default = "default_true")]
    refund: bool,
    reason: String,
}

fn default_true() -> bool {
    true
}

pub async fn cancel_for_student(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<AdminCancelInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input.reason.trim().is_empty() {
        return Err(AppError::InvalidInput("reason_required"));
    }
    let outcome =
        service::admin_override_cancel(&state.pool, id, admin.0, input.refund, input.reason)
            .await?;
    Ok(Json(serde_json::json!({"refunded": outcome.refunded})))
}

#[derive(Deserialize)]
pub struct AdminRescheduleInput {
    new_session_id: Uuid,
    reason: String,
}

pub async fn reschedule_booking(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<AdminRescheduleInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input.reason.trim().is_empty() {
        return Err(AppError::InvalidInput("reason_required"));
    }
    let new_booking_id = service::admin_override_reschedule(
        &state.pool,
        id,
        input.new_session_id,
        admin.0,
        input.reason,
    )
    .await?;
    Ok(Json(serde_json::json!({"booking_id": new_booking_id})))
}

pub async fn delete_student(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let result = sqlx::query(
        "UPDATE app_user SET status = 'disabled', updated_at = now() WHERE id = $1 AND role = 'student'",
    )
    .bind(id)
    .execute(&state.pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::BookingNotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct CreateCreditLotInput {
    package_id: Uuid,
    sessions_total: i32,
    expires_at: DateTime<Utc>,
    branch_id: Option<Uuid>,
}

pub async fn create_credit_lot(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path(student_id): Path<Uuid>,
    Json(input): Json<CreateCreditLotInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    if input.sessions_total <= 0 {
        return Err(AppError::InvalidInput("invalid_sessions_total"));
    }
    if input.expires_at <= Utc::now() {
        return Err(AppError::InvalidInput("invalid_expiry"));
    }
    let student_ok: (bool,) =
        sqlx::query_as("SELECT EXISTS(SELECT 1 FROM app_user WHERE id = $1 AND role = 'student')")
            .bind(student_id)
            .fetch_one(&state.pool)
            .await?;
    if !student_ok.0 {
        return Err(AppError::BookingNotFound);
    }
    let package_ok: (bool,) =
        sqlx::query_as("SELECT EXISTS(SELECT 1 FROM course_package WHERE id = $1)")
            .bind(input.package_id)
            .fetch_one(&state.pool)
            .await?;
    if !package_ok.0 {
        return Err(AppError::InvalidInput("invalid_package"));
    }

    let mut tx = state.pool.begin().await?;
    let (lot_id,): (Uuid,) = sqlx::query_as(
        r#"INSERT INTO credit_lot
             (student_id, package_id, sessions_total, sessions_remaining, activated_at, expires_at, status, branch_id)
           VALUES ($1, $2, $3, $3, now(), $4, 'active', $5) RETURNING id"#,
    )
    .bind(student_id)
    .bind(input.package_id)
    .bind(input.sessions_total)
    .bind(input.expires_at)
    .bind(input.branch_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO credit_ledger (student_id, lot_id, delta, balance_after, reason, actor_id)
           VALUES ($1, $2, $3, $3, 'admin_manual_grant', $4)"#,
    )
    .bind(student_id)
    .bind(lot_id)
    .bind(input.sessions_total)
    .bind(admin.0)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"lot_id": lot_id})),
    ))
}

#[derive(Deserialize)]
pub struct AdjustCreditInput {
    delta: Option<i32>,
    expires_at: Option<DateTime<Utc>>,
    reason: String,
}

pub async fn adjust_credit(
    State(state): State<AppState>,
    admin: AuthAdmin,
    Path((student_id, lot_id)): Path<(Uuid, Uuid)>,
    Json(input): Json<AdjustCreditInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    if input.reason.trim().is_empty() || (input.delta.is_none() && input.expires_at.is_none()) {
        return Err(AppError::InvalidInput("adjustment_and_reason_required"));
    }
    let mut tx = state.pool.begin().await?;
    let lot: Option<(i32, i32, DateTime<Utc>)> = sqlx::query_as(
        "SELECT sessions_total, sessions_remaining, expires_at FROM credit_lot WHERE id = $1 AND student_id = $2 FOR UPDATE",
    ).bind(lot_id).bind(student_id).fetch_optional(&mut *tx).await?;
    let (mut total, mut remaining, old_expiry) = lot.ok_or(AppError::BookingNotFound)?;
    if let Some(delta) = input.delta {
        remaining = remaining
            .checked_add(delta)
            .ok_or(AppError::InvalidInput("invalid_credit_delta"))?;
        if remaining < 0 {
            return Err(AppError::InvalidInput("insufficient_credit"));
        }
        total = total.max(remaining);
        sqlx::query(
            "UPDATE credit_lot SET sessions_total = $2, sessions_remaining = $3 WHERE id = $1",
        )
        .bind(lot_id)
        .bind(total)
        .bind(remaining)
        .execute(&mut *tx)
        .await?;
        if delta != 0 {
            sqlx::query(
                r#"INSERT INTO credit_ledger (student_id, lot_id, delta, balance_after, reason, actor_id, metadata)
                   VALUES ($1, $2, $3, $4, 'admin_adjustment', $5, jsonb_build_object('reason', $6::text))"#,
            ).bind(student_id).bind(lot_id).bind(delta).bind(remaining).bind(admin.0).bind(&input.reason)
                .execute(&mut *tx).await?;
        }
    }
    if let Some(new_expiry) = input.expires_at {
        sqlx::query("UPDATE credit_lot SET expires_at = $2 WHERE id = $1")
            .bind(lot_id)
            .bind(new_expiry)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO credit_expiry_change (credit_lot_id, old_expires_at, new_expires_at, reason, changed_by) VALUES ($1, $2, $3, $4, $5)",
        ).bind(lot_id).bind(old_expiry).bind(new_expiry).bind(&input.reason).bind(admin.0)
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({"sessions_remaining": remaining})))
}

#[derive(Serialize)]
pub struct CreditHistoryEntry {
    kind: &'static str,
    at: DateTime<Utc>,
    reason: String,
    detail: serde_json::Value,
    actor_name: Option<String>,
}

pub async fn credit_history(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path((student_id, lot_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<CreditHistoryEntry>>, AppError> {
    let lot_ok: (bool,) =
        sqlx::query_as("SELECT EXISTS(SELECT 1 FROM credit_lot WHERE id = $1 AND student_id = $2)")
            .bind(lot_id)
            .bind(student_id)
            .fetch_one(&state.pool)
            .await?;
    if !lot_ok.0 {
        return Err(AppError::BookingNotFound);
    }

    let ledger: Vec<(i32, i32, String, Option<String>, DateTime<Utc>, Option<String>)> = sqlx::query_as(
        r#"SELECT l.delta, l.balance_after, l.reason, l.metadata->>'reason', l.created_at, u.full_name
           FROM credit_ledger l LEFT JOIN app_user u ON u.id = l.actor_id
           WHERE l.lot_id = $1
           ORDER BY l.created_at DESC"#,
    )
    .bind(lot_id)
    .fetch_all(&state.pool)
    .await?;

    let expiry: Vec<(DateTime<Utc>, DateTime<Utc>, String, DateTime<Utc>, String)> =
        sqlx::query_as(
            r#"SELECT e.old_expires_at, e.new_expires_at, e.reason, e.changed_at, u.full_name
           FROM credit_expiry_change e JOIN app_user u ON u.id = e.changed_by
           WHERE e.credit_lot_id = $1
           ORDER BY e.changed_at DESC"#,
        )
        .bind(lot_id)
        .fetch_all(&state.pool)
        .await?;

    let mut entries: Vec<CreditHistoryEntry> = Vec::new();
    for (delta, balance_after, reason, metadata_reason, created_at, actor_name) in ledger {
        let display_reason = metadata_reason.unwrap_or(reason);
        entries.push(CreditHistoryEntry {
            kind: "credit",
            at: created_at,
            reason: display_reason,
            detail: serde_json::json!({"delta": delta, "balance_after": balance_after}),
            actor_name,
        });
    }
    for (old_expiry, new_expiry, reason, changed_at, actor_name) in expiry {
        entries.push(CreditHistoryEntry {
            kind: "expiry",
            at: changed_at,
            reason,
            detail: serde_json::json!({"old_expires_at": old_expiry, "new_expires_at": new_expiry}),
            actor_name: Some(actor_name),
        });
    }
    entries.sort_by(|a, b| b.at.cmp(&a.at));

    Ok(Json(entries))
}

#[derive(Deserialize)]
pub struct ProductMappingInput {
    haravan_product_id: Option<String>,
    haravan_variant_id: String,
    package_id: Uuid,
    branch_id: Option<Uuid>,
}

#[derive(Serialize)]
pub struct ProductMappingView {
    id: Uuid,
    haravan_product_id: Option<String>,
    haravan_variant_id: String,
    package_id: Uuid,
    package_name: String,
    haravan_sku: Option<String>,
    branch_id: Option<Uuid>,
    branch_name: Option<String>,
    active: bool,
}

#[derive(Deserialize)]
pub struct ProductMappingQuery {
    branch_id: Option<Uuid>,
    active: Option<bool>,
    q: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct IdCursor {
    id: Uuid,
}

pub async fn product_mappings(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Query(query): Query<ProductMappingQuery>,
) -> Result<Json<Page<ProductMappingView>>, AppError> {
    let limit = pagination::clamp_limit(query.limit);
    let cursor = pagination::decode_cursor::<IdCursor>(query.cursor.as_deref());
    let like = query.q.as_ref().map(|q| format!("%{}%", q.trim()));

    let rows: Vec<(
        Uuid,
        Option<String>,
        String,
        Uuid,
        String,
        Option<String>,
        Option<Uuid>,
        Option<String>,
        bool,
    )> = sqlx::query_as(
        r#"SELECT hpm.id, hpm.haravan_product_id, hpm.haravan_variant_id,
                      cp.id, cp.name, cp.haravan_sku, br.id, br.name, hpm.active
               FROM haravan_product_mapping hpm
               JOIN course_package cp ON cp.id = hpm.package_id
               LEFT JOIN branch br ON br.id = hpm.branch_id
               WHERE ($1::uuid IS NULL OR hpm.branch_id = $1)
                 AND ($2::bool IS NULL OR hpm.active = $2)
                 AND ($3::text IS NULL OR cp.name ILIKE $3 OR cp.haravan_sku ILIKE $3)
                 AND ($4::uuid IS NULL OR hpm.id > $4)
               ORDER BY hpm.id
               LIMIT $5"#,
    )
    .bind(query.branch_id)
    .bind(query.active)
    .bind(&like)
    .bind(cursor.as_ref().map(|c| c.id))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let items: Vec<ProductMappingView> = rows
        .into_iter()
        .map(|r| ProductMappingView {
            id: r.0,
            haravan_product_id: r.1,
            haravan_variant_id: r.2,
            package_id: r.3,
            package_name: r.4,
            haravan_sku: r.5,
            branch_id: r.6,
            branch_name: r.7,
            active: r.8,
        })
        .collect();

    Ok(Json(pagination::paginate(items, limit, |m| IdCursor {
        id: m.id,
    })))
}

pub async fn create_product_mapping(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Json(input): Json<ProductMappingInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let (id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO haravan_product_mapping (haravan_product_id, haravan_variant_id, package_id, branch_id) VALUES ($1, $2, $3, $4) RETURNING id",
    ).bind(input.haravan_product_id).bind(input.haravan_variant_id).bind(input.package_id).bind(input.branch_id)
        .fetch_one(&state.pool).await.map_err(map_unique)?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"mapping_id": id})),
    ))
}

#[derive(Deserialize)]
pub struct UpdateProductMappingInput {
    haravan_product_id: Option<String>,
    haravan_variant_id: Option<String>,
    package_id: Option<Uuid>,
    branch_id: Option<Uuid>,
    active: Option<bool>,
}

pub async fn update_product_mapping(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateProductMappingInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let result = sqlx::query(
        r#"UPDATE haravan_product_mapping
           SET haravan_product_id = COALESCE($2, haravan_product_id),
               haravan_variant_id = COALESCE($3, haravan_variant_id),
               package_id = COALESCE($4, package_id),
               branch_id = COALESCE($5, branch_id),
               active = COALESCE($6, active)
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(input.haravan_product_id)
    .bind(input.haravan_variant_id)
    .bind(input.package_id)
    .bind(input.branch_id)
    .bind(input.active)
    .execute(&state.pool)
    .await
    .map_err(map_unique)?;
    if result.rows_affected() == 0 {
        return Err(AppError::BookingNotFound);
    }
    Ok(Json(serde_json::json!({"updated": true})))
}

#[derive(Deserialize)]
pub struct PackageClassTypesInput {
    class_type_ids: Vec<Uuid>,
}

pub async fn set_package_class_types(
    State(state): State<AppState>,
    _admin: AuthAdmin,
    Path(package_id): Path<Uuid>,
    Json(input): Json<PackageClassTypesInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.pool.begin().await?;
    sqlx::query("DELETE FROM package_class_type WHERE package_id = $1")
        .bind(package_id)
        .execute(&mut *tx)
        .await?;
    for class_type_id in input.class_type_ids {
        sqlx::query("INSERT INTO package_class_type (package_id, class_type_id) VALUES ($1, $2)")
            .bind(package_id)
            .bind(class_type_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({"updated": true})))
}

fn hash_password(password: &str) -> Result<String, AppError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|_| AppError::Integration("password_hash_failed"))
}

fn map_unique(error: sqlx::Error) -> AppError {
    if let Some(db) = error.as_database_error() {
        if db.is_unique_violation() {
            return match db.constraint() {
                Some("uniq_user_email") => AppError::InvalidInput("email_already_exists"),
                Some("uniq_user_phone_role") => AppError::InvalidInput("phone_already_exists"),
                _ => AppError::Conflict,
            };
        }
    }
    AppError::Db(error)
}

#[cfg(test)]
mod zns_delivery_tests {
    use super::*;
    use serde_json::{Value, json};

    #[tokio::test]
    #[ignore = "requires isolated local TEST_DATABASE_URL ending in _zns_test and ZNS_APP_ID/ZNS_APP_SECRET"]
    async fn admin_zalo_delivery_and_public_email_are_separate() {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        let database: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(database.ends_with("_zns_test"));
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let student: Uuid = sqlx::query_scalar("INSERT INTO app_user(role, full_name, email, phone) VALUES ('student','Test Student','student@example.test','0901234567') RETURNING id").fetch_one(&pool).await.unwrap();
        let admin: Uuid = sqlx::query_scalar("INSERT INTO app_user(role, full_name, email) VALUES ('admin','Test Admin','admin@example.test') RETURNING id").fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO auth_session(user_id,token_hash,expires_at) VALUES ($1,$2,now()+interval '1 hour')")
            .bind(admin).bind(crate::auth::token_hash("test-admin")).execute(&pool).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::router(AppState { pool: pool.clone() });
        let server = tokio::spawn(async {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        assert_eq!(
            client
                .post(format!("{base}/auth/magic-links"))
                .json(&json!({"email":"student@example.test"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sms_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "public login must never queue paid Zalo messages");
        let path = format!("{base}/admin/students/{student}/magic-link?channel=zalo");
        assert_eq!(
            client.post(&path).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let response = client
            .post(&path)
            .bearer_auth("test-admin")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let outbox: Value = response.json().await.unwrap();
        let payload: Value = sqlx::query_scalar("SELECT payload FROM sms_outbox WHERE id=$1")
            .bind(Uuid::parse_str(outbox["id"].as_str().unwrap()).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(payload["name"], "Test Student");
        assert!(
            payload["student_code"]
                .as_str()
                .unwrap()
                .starts_with("FORM-")
        );
        // Exercise the worker's VecDeque batch against a local ZNS stand-in.
        let zns_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let zns_url = format!(
            "http://{}/message/template",
            zns_listener.local_addr().unwrap()
        );
        let zns_app = axum::Router::new().route(
            "/message/template",
            axum::routing::post(|Json(body): Json<Value>| async move {
                assert_eq!(body["phone"], "84901234567");
                assert_eq!(body["template_data"]["name"], "Test Student");
                Json(json!({"error": 0, "data": {"msg_id": "test-zns-id"}}))
            }),
        );
        let zns_server = tokio::spawn(async move {
            axum::serve(zns_listener, zns_app).await.unwrap();
        });
        crate::zns::flush(&pool, &client, "test-access-token", &zns_url)
            .await
            .unwrap();
        let (status, attempts): (String, i32) =
            sqlx::query_as("SELECT status, attempts FROM sms_outbox WHERE id = $1")
                .bind(Uuid::parse_str(outbox["id"].as_str().unwrap()).unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((status.as_str(), attempts), ("sent", 1));
        zns_server.abort();
        let login_token = payload["login_token"].as_str().unwrap();
        assert_eq!(
            client
                .post(format!("{base}/auth/magic/exchange"))
                .json(&json!({"token":login_token}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{base}/auth/magic/exchange"))
                .json(&json!({"token":login_token}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(&path)
                .bearer_auth("test-admin")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        sqlx::query("UPDATE sms_outbox SET created_at=now()-interval '2 minutes'")
            .execute(&pool)
            .await
            .unwrap();
        let a = client.post(&path).bearer_auth("test-admin").send();
        let b = client.post(&path).bearer_auth("test-admin").send();
        let (a, b) = tokio::join!(a, b);
        let statuses = [a.unwrap().status(), b.unwrap().status()];
        assert!(statuses.contains(&StatusCode::OK));
        assert!(statuses.contains(&StatusCode::TOO_MANY_REQUESTS));
        sqlx::query("UPDATE sms_outbox SET created_at=now()-interval '2 minutes'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sms_outbox(recipient,template,payload,created_at) SELECT '0901234567','magic_link','{}'::jsonb,now()-interval '2 minutes' FROM generate_series(1,3)").execute(&pool).await.unwrap();
        let response = client
            .post(&path)
            .bearer_auth("test-admin")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "zns_daily_limit"
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM email_outbox WHERE recipient='student@example.test'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "admin Zalo sends must not send email too");
        server.abort();
        pool.close().await;
    }
}
