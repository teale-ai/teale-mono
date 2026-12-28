//! Sponsored accounts: Teale pays for what the account spends on the fleet,
//! up to a daily ceiling.
//!
//! A sponsored account is served without a look at its wallet. Each request
//! is priced, recorded and paid out to the suppliers like any other; the
//! credits for it are created when it settles, the way a grant creates them,
//! and spent in the same transaction (see `ledger::settle_request`). The
//! account's own balance is neither needed nor touched.
//!
//! `account_sponsorships` is append-only: every set and every lift is a row,
//! and the newest row of an account is its state. A lift is a row without a
//! ceiling. An account without a row is an ordinary account.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::db::{unix_now, DbPool};
use crate::ledger::{normalize_account_email, normalize_account_user_id};

/// The ceiling holds for any stretch of this length, not for a calendar day.
pub const CEILING_WINDOW_SECONDS: i64 = 86_400;

/// Answered from `idx_account_ledger_spent` alone.
const SPENT_IN_WINDOW: &str = "SELECT COALESCE(SUM(-amount), 0) FROM account_ledger
     WHERE account_user_id = ? AND type = 'SPENT' AND asset = 'credits' AND timestamp > ?";

/// An account's newest `account_sponsorships` row, with what the account
/// spent in the last 24 hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sponsorship {
    pub account_user_id: String,
    pub email: Option<String>,
    /// `None` once the sponsorship is lifted.
    pub daily_ceiling_credits: Option<i64>,
    pub note: String,
    pub set_at: i64,
    #[serde(rename = "spentLast24hCredits")]
    pub spent_last_24h_credits: i64,
}

/// How an operator names an account.
#[derive(Debug, Clone, Copy)]
pub enum AccountName<'a> {
    Id(&'a str),
    Email(&'a str),
}

#[derive(Debug, thiserror::Error)]
pub enum SponsorshipError {
    #[error("dailyCeilingCredits must be above zero, or null to lift the sponsorship")]
    InvalidCeiling,
    #[error("note must not be empty")]
    EmptyNote,
    #[error("account not found")]
    AccountNotFound,
    #[error("more than one account has this email; name the account by its id")]
    AmbiguousEmail,
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// Sponsor an account up to `daily_ceiling_credits`, or lift its sponsorship
/// with `None`. The account must exist: a name nobody has is refused and
/// creates nothing.
pub fn set(
    pool: &DbPool,
    account: AccountName<'_>,
    daily_ceiling_credits: Option<i64>,
    note: &str,
) -> Result<Sponsorship, SponsorshipError> {
    if daily_ceiling_credits.is_some_and(|ceiling| ceiling <= 0) {
        return Err(SponsorshipError::InvalidCeiling);
    }
    let note = note.trim();
    if note.is_empty() {
        return Err(SponsorshipError::EmptyNote);
    }
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let (account_user_id, email) = find_account(&tx, account)?;
    tx.execute(
        "INSERT INTO account_sponsorships
            (account_user_id, daily_ceiling_credits, note, set_at)
         VALUES (?, ?, ?, ?)",
        params![account_user_id, daily_ceiling_credits, note, now],
    )?;
    let spent_last_24h_credits = spent_in_window(&tx, &account_user_id, now)?;
    tx.commit()?;
    Ok(Sponsorship {
        account_user_id,
        email,
        daily_ceiling_credits,
        note: note.to_string(),
        set_at: now,
        spent_last_24h_credits,
    })
}

/// The accounts that are sponsored now, oldest sponsorship first.
pub fn list(pool: &DbPool) -> anyhow::Result<Vec<Sponsorship>> {
    let conn = pool.lock();
    let now = unix_now();
    let mut stmt = conn.prepare(
        "SELECT s.account_user_id, w.email, s.daily_ceiling_credits, s.note, s.set_at
         FROM account_sponsorships s
         JOIN account_wallets w ON w.account_user_id = s.account_user_id
         WHERE s.daily_ceiling_credits IS NOT NULL
           AND s.id = (SELECT MAX(id) FROM account_sponsorships
                       WHERE account_user_id = s.account_user_id)
         ORDER BY s.id ASC",
    )?;
    let mut sponsorships = stmt
        .query_map([], |r| {
            Ok(Sponsorship {
                account_user_id: r.get(0)?,
                email: r.get(1)?,
                daily_ceiling_credits: r.get(2)?,
                note: r.get(3)?,
                set_at: r.get(4)?,
                spent_last_24h_credits: 0,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for sponsorship in &mut sponsorships {
        sponsorship.spent_last_24h_credits =
            spent_in_window(&conn, &sponsorship.account_user_id, now)?;
    }
    Ok(sponsorships)
}

/// `remaining_locked` for the pre-flight check. A failed read counts as not
/// sponsored: the request then meets the wallet's balance.
pub fn remaining(pool: &DbPool, account_user_id: &str) -> Option<i64> {
    let conn = pool.lock();
    remaining_locked(&conn, account_user_id, unix_now()).unwrap_or_else(|e| {
        tracing::warn!("sponsorship read failed: {}", e);
        None
    })
}

/// What the ceiling of a sponsored account still allows at `now`: the ceiling
/// less the account's SPENT rows of the last 24 hours, never below zero.
/// `None` for an account that is not sponsored.
pub(crate) fn remaining_locked(
    conn: &Connection,
    account_user_id: &str,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    let ceiling: Option<i64> = conn
        .query_row(
            "SELECT daily_ceiling_credits FROM account_sponsorships
             WHERE account_user_id = ? ORDER BY id DESC LIMIT 1",
            [account_user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(ceiling) = ceiling else {
        return Ok(None);
    };
    let spent = spent_in_window(conn, account_user_id, now)?;
    Ok(Some(ceiling.saturating_sub(spent).max(0)))
}

fn spent_in_window(conn: &Connection, account_user_id: &str, now: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        SPENT_IN_WINDOW,
        params![account_user_id, now - CEILING_WINDOW_SECONDS],
        |r| r.get(0),
    )
}

/// The id and email of an existing account. An id is tried as given before
/// its canonical form, so that a wallet stored under another spelling can
/// still be named.
fn find_account(
    conn: &Connection,
    account: AccountName<'_>,
) -> Result<(String, Option<String>), SponsorshipError> {
    let row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?));
    match account {
        AccountName::Id(id) => {
            let id = id.trim();
            conn.query_row(
                "SELECT account_user_id, email FROM account_wallets
                 WHERE account_user_id IN (?1, ?2)
                 ORDER BY account_user_id = ?1 DESC LIMIT 1",
                [id, &normalize_account_user_id(id)],
                row,
            )
            .optional()?
            .ok_or(SponsorshipError::AccountNotFound)
        }
        AccountName::Email(email) => {
            let email = normalize_account_email(email).ok_or(SponsorshipError::AccountNotFound)?;
            let mut stmt = conn.prepare(
                "SELECT account_user_id, email FROM account_wallets
                 WHERE LOWER(email) = ? LIMIT 2",
            )?;
            let mut found = stmt
                .query_map([email], row)?
                .collect::<Result<Vec<_>, _>>()?;
            match (found.pop(), found.is_empty()) {
                (None, _) => Err(SponsorshipError::AccountNotFound),
                (Some(only), true) => Ok(only),
                (Some(_), false) => Err(SponsorshipError::AmbiguousEmail),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;

    fn add_account(pool: &DbPool, account_user_id: &str, email: Option<&str>) {
        pool.lock()
            .execute(
                "INSERT INTO account_wallets (account_user_id, email, created_at, updated_at)
                 VALUES (?, ?, 1, 1)",
                params![account_user_id, email],
            )
            .unwrap();
    }

    fn add_row(pool: &DbPool, account_user_id: &str, type_: &str, amount: i64, timestamp: i64) {
        pool.lock()
            .execute(
                "INSERT INTO account_ledger (account_user_id, asset, amount, type, timestamp)
                 VALUES (?, 'credits', ?, ?, ?)",
                params![account_user_id, amount, type_, timestamp],
            )
            .unwrap();
    }

    fn count(pool: &DbPool, table: &str) -> i64 {
        pool.lock()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn every_set_and_every_lift_is_a_row_and_the_newest_one_counts() {
        let pool = open_in_memory().unwrap();
        add_account(&pool, "acc", Some("Site@Example.com"));
        assert_eq!(remaining(&pool, "acc"), None);

        let set_100 = set(&pool, AccountName::Id("acc"), Some(100), "site key").unwrap();
        assert_eq!(set_100.daily_ceiling_credits, Some(100));
        assert_eq!(remaining(&pool, "acc"), Some(100));
        set(
            &pool,
            AccountName::Email(" site@example.COM "),
            Some(40),
            "less",
        )
        .unwrap();
        assert_eq!(remaining(&pool, "acc"), Some(40));

        let lifted = set(&pool, AccountName::Id("acc"), None, "  page is gone ").unwrap();
        assert_eq!(lifted.daily_ceiling_credits, None);
        assert_eq!(remaining(&pool, "acc"), None);
        assert_eq!(list(&pool).unwrap(), vec![]);

        let conn = pool.lock();
        let rows: Vec<(String, Option<i64>, String, bool)> = conn
            .prepare(
                "SELECT account_user_id, daily_ceiling_credits, note, set_at > 0
                 FROM account_sponsorships ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let row = |ceiling, note: &str| ("acc".to_string(), ceiling, note.to_string(), true);
        assert_eq!(
            rows,
            vec![
                row(Some(100), "site key"),
                row(Some(40), "less"),
                row(None, "page is gone"),
            ]
        );
    }

    #[test]
    fn the_window_rolls_and_counts_only_spent_rows_of_this_account() {
        let pool = open_in_memory().unwrap();
        add_account(&pool, "acc", None);
        add_account(&pool, "other", None);
        set(&pool, AccountName::Id("acc"), Some(1_000), "n").unwrap();
        let now = 2_000_000;
        add_row(&pool, "acc", "SPENT", -400, now - 86_400);
        add_row(&pool, "acc", "SPENT", -30, now - 86_399);
        add_row(&pool, "acc", "SPENT", -7, now);
        add_row(&pool, "acc", "SPONSOR_MINT", 7, now);
        add_row(&pool, "acc", "BONUS", 500, now);
        add_row(&pool, "acc", "TRANSFER_OUT", -300, now);
        add_row(&pool, "other", "SPENT", -600, now);

        let at = |now| remaining_locked(&pool.lock(), "acc", now).unwrap();
        // The row of exactly 24 hours ago has left the window.
        assert_eq!(at(now), Some(963));
        assert_eq!(at(now - 1), Some(563));
        assert_eq!(at(now + 1), Some(993));
        assert_eq!(at(now + 86_400), Some(1_000));

        // Spending past the ceiling leaves nothing, never less than nothing.
        add_row(&pool, "acc", "SPENT", -5_000, now);
        assert_eq!(at(now), Some(0));
        assert_eq!(remaining_locked(&pool.lock(), "other", now).unwrap(), None);
    }

    #[test]
    fn the_window_is_summed_from_its_index_alone() {
        let pool = open_in_memory().unwrap();
        let plan: String = pool
            .lock()
            .query_row(
                &format!("EXPLAIN QUERY PLAN {SPENT_IN_WINDOW}"),
                params!["acc", 1],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("USING COVERING INDEX idx_account_ledger_spent"),
            "{plan}"
        );
    }

    #[test]
    fn list_shows_the_sponsored_accounts_with_what_they_spent() {
        let pool = open_in_memory().unwrap();
        for id in ["a", "b", "c"] {
            add_account(&pool, id, None);
            set(&pool, AccountName::Id(id), Some(50), id).unwrap();
        }
        set(&pool, AccountName::Id("b"), None, "lifted").unwrap();
        set(&pool, AccountName::Id("a"), Some(80), "raised").unwrap();
        add_row(&pool, "c", "SPENT", -20, unix_now());

        let rows: Vec<_> = list(&pool)
            .unwrap()
            .into_iter()
            .map(|s| {
                (
                    s.account_user_id,
                    s.daily_ceiling_credits,
                    s.note,
                    s.spent_last_24h_credits,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("c".into(), Some(50), "c".into(), 20),
                ("a".into(), Some(80), "raised".into(), 0),
            ]
        );
    }

    #[test]
    fn refusals_write_nothing() {
        let pool = open_in_memory().unwrap();
        add_account(&pool, "acc", Some("twice@example.com"));
        add_account(&pool, "acc-2", Some("Twice@example.com"));
        let refused = |account, ceiling, note| set(&pool, account, ceiling, note).unwrap_err();

        for ceiling in [0, -1, i64::MIN] {
            let err = refused(AccountName::Id("acc"), Some(ceiling), "n");
            assert!(matches!(err, SponsorshipError::InvalidCeiling), "{err}");
        }
        for note in ["", " \n\t "] {
            for ceiling in [Some(5), None] {
                let err = refused(AccountName::Id("acc"), ceiling, note);
                assert!(matches!(err, SponsorshipError::EmptyNote), "{err}");
            }
        }
        for account in [
            AccountName::Id("acc-3"),
            AccountName::Id(""),
            AccountName::Email("nobody@example.com"),
            AccountName::Email("acc"),
            AccountName::Email("%"),
        ] {
            for ceiling in [Some(5), None] {
                let err = refused(account, ceiling, "n");
                assert!(matches!(err, SponsorshipError::AccountNotFound), "{err}");
            }
        }
        let err = refused(AccountName::Email("twice@example.com"), Some(5), "n");
        assert!(matches!(err, SponsorshipError::AmbiguousEmail), "{err}");

        assert_eq!(count(&pool, "account_sponsorships"), 0);
        assert_eq!(count(&pool, "account_wallets"), 2);
    }

    #[test]
    fn an_id_is_found_as_stored_and_in_its_canonical_form() {
        let pool = open_in_memory().unwrap();
        let upper = "270E90AF-0000-4DF1-949B-1A0BA1F705EE";
        let lower = upper.to_lowercase();
        add_account(&pool, upper, None);
        let named = |id: &str| {
            set(&pool, AccountName::Id(id), Some(5), "n")
                .unwrap()
                .account_user_id
        };
        assert_eq!(named(&lower), upper);
        assert_eq!(named(&format!(" {upper} ")), upper);
        // An older wallet stored in lower case is named by its own spelling.
        add_account(&pool, &lower, None);
        assert_eq!(named(&lower), lower);
        assert_eq!(named(upper), upper);
    }

    #[test]
    fn genesis_reset_clears_sponsorships_with_their_accounts() {
        let pool = open_in_memory().unwrap();
        add_account(&pool, "acc", None);
        set(&pool, AccountName::Id("acc"), Some(5), "n").unwrap();
        crate::ledger::reset_genesis(&pool).unwrap();
        assert_eq!(count(&pool, "account_sponsorships"), 0);
        // The same id signing up again starts as an ordinary account.
        add_account(&pool, "acc", None);
        assert_eq!(remaining(&pool, "acc"), None);
    }
}
