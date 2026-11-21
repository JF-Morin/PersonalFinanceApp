/// Home page handlers — balance summary, spending chart, and stats row.
///
/// The page uses HTMX SSE triggers to auto-refresh its three sections whenever
/// the `transactions` or `imports` SSE events fire.  Each section has a dedicated
/// partial endpoint (`/home/balances`, `/home/chart-part`, `/home/stats-row`) so
/// HTMX can swap each one independently without reloading the full page.
use axum::{extract::State, response::Html};
use axum_extra::extract::cookie::SignedCookieJar;
use std::collections::HashMap;

use crate::{db::DbPool, error::AppResult, models::{Currency, UserPairBalance}, AppState};
use super::base_context;

/// The default currency (every amount on the home page is in it) and how many complete
/// transactions are still in another one — rows from before conversions existed; saving
/// the preferences converts them (`transactions::change_default_currency`).
#[derive(serde::Serialize)]
struct HomeCurrency {
    name: String,
    symbol: String,
    /// Complete transactions left out because they aren't in this currency.
    other_currency_count: i64,
}

async fn home_currency(db: &DbPool) -> AppResult<(i64, HomeCurrency)> {
    let id = crate::currency::default_currency_id(db).await;
    let (name, symbol): (String, String) = sqlx::query_as("SELECT name, symbol FROM currencies WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?
        .unwrap_or_default();
    let other_currency_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transactions t JOIN transaction_status s ON t.status_id = s.id \
         WHERE s.name = 'complete' AND t.currency_id != ?",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok((id, HomeCurrency { name, symbol, other_currency_count }))
}

/// Compute net balances between every pair of users, in the default currency
/// (`currency_id`; transactions in another currency are left out, see `HomeCurrency`).
///
/// Logic overview:
///   For each complete transaction owned by user A:
///     - A paid the full amount (expense = negative, income = positive).
///     - Each other user B who has a share% owes A that share of the expense,
///       or is owed by A that share of the income.
///   The net for the pair (A, B) is: sum of A's portions for B  −  sum of B's portions for A.
///   If the net is positive, A owes B; if negative, B owes A.
async fn compute_balances(db: &DbPool, currency_id: i64) -> AppResult<Vec<UserPairBalance>> {
    // Amounts are converted to the default currency (`amount_cents`, see currency.rs) and
    // summed in cents; each participant's portion is rounded to the cent.
    // Query 1: all complete transactions — owner pays/receives the full amount.
    let owner_rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        r#"
        SELECT t.owner_id, t.currency_id, t.amount_cents
        FROM transactions t
        JOIN transaction_status s ON t.status_id = s.id
        WHERE s.name = 'complete' AND t.currency_id = ?
        "#
    )
    .bind(currency_id)
    .fetch_all(db)
    .await?;

    // Query 2: non-owner shares — what each participant owes (or is owed by) the owner.
    let share_rows: Vec<(i64, i64, i64, i64, f64)> = sqlx::query_as(
        r#"
        SELECT t.owner_id, ts.user_id, t.currency_id, t.amount_cents, ts.share
        FROM transaction_shares ts
        JOIN transactions t ON ts.transaction_id = t.id
        JOIN transaction_status s ON t.status_id = s.id
        WHERE s.name = 'complete' AND ts.user_id != t.owner_id AND t.currency_id = ?
        "#
    )
    .bind(currency_id)
    .fetch_all(db)
    .await?;

    let all_users = sqlx::query_as::<_, crate::models::User>("SELECT * FROM users ORDER BY id")
        .fetch_all(db)
        .await?;

    let currencies = sqlx::query_as::<_, Currency>("SELECT * FROM currencies ORDER BY name")
        .fetch_all(db)
        .await?;
    let currency_symbols: HashMap<i64, String> =
        currencies.iter().map(|c| (c.id, c.symbol.clone())).collect();
    let user_names: HashMap<i64, String> =
        all_users.iter().map(|u| (u.id, u.display_name())).collect();

    // Per-owner totals: the full transaction amounts (not share-weighted).
    // Key: (owner_id, currency_id)
    let mut total_debit:  HashMap<(i64, i64), i64> = HashMap::new();
    let mut total_credit: HashMap<(i64, i64), i64> = HashMap::new();

    for (owner_id, currency_id, cents) in &owner_rows {
        if *cents < 0 {
            *total_debit.entry((*owner_id, *currency_id)).or_insert(0) += cents;
        } else {
            *total_credit.entry((*owner_id, *currency_id)).or_insert(0) += cents;
        }
    }

    // Cross-user obligations: amount * share% that the non-owner participant owes the owner.
    // Negative portion = participant owes owner (expense); positive = owner owes participant (income).
    // Key: (owner_id, other_user_id, currency_id)
    let mut debit_for_other:  HashMap<(i64, i64, i64), i64> = HashMap::new();
    let mut credit_for_other: HashMap<(i64, i64, i64), i64> = HashMap::new();

    for (owner_id, user_id, currency_id, cents, share) in &share_rows {
        let portion = crate::currency::portion(*cents, *share);
        if *cents < 0 {
            *debit_for_other.entry((*owner_id, *user_id, *currency_id)).or_insert(0) += portion;
        } else {
            *credit_for_other.entry((*owner_id, *user_id, *currency_id)).or_insert(0) += portion;
        }
    }

    let user_ids: Vec<i64> = all_users.iter().map(|u| u.id).collect();
    let mut result: Vec<UserPairBalance> = Vec::new();

    // Special case: only one user — show totals against a placeholder "Autre personne".
    if user_ids.len() == 1 {
        let uid1 = user_ids[0];
        let uname1 = user_names.get(&uid1).cloned().unwrap_or_default();
        let placeholder = "Autre personne".to_string();

        let cids: std::collections::HashSet<i64> = total_debit.keys()
            .chain(total_credit.keys())
            .filter(|&&(uid, _)| uid == uid1)
            .map(|&(_, cid)| cid)
            .collect();

        for cid in cids {
            let u1_td  = total_debit .get(&(uid1, cid)).copied().unwrap_or(0);
            let u1_tc  = total_credit.get(&(uid1, cid)).copied().unwrap_or(0);

            if u1_td == 0 && u1_tc == 0 { continue; }

            let sym = currency_symbols.get(&cid).cloned().unwrap_or_default();
            result.push(UserPairBalance {
                user1_name:             uname1.clone(),
                user1_total_debit_cents:      u1_td,
                user1_total_credit_cents:     u1_tc,
                user1_debit_for_other_cents:  0,
                user1_credit_for_other_cents: 0,
                user1_total_for_other_cents:  0,
                user2_name:             placeholder.clone(),
                user2_total_debit_cents:      0,
                user2_total_credit_cents:     0,
                user2_debit_for_other_cents:  0,
                user2_credit_for_other_cents: 0,
                user2_total_for_other_cents:  0,
                debtor:     String::new(),
                creditor:   String::new(),
                net_amount_cents: 0,
                currency_symbol: sym,
            });
        }
        return Ok(result);
    }

    // Multi-user: iterate every unique pair (i, j) with i < j to avoid double-counting.
    for i in 0..user_ids.len() {
        for j in (i + 1)..user_ids.len() {
            let uid1 = user_ids[i];
            let uid2 = user_ids[j];

            // Collect all currencies that appear in either user's transactions.
            let mut cids: std::collections::HashSet<i64> = std::collections::HashSet::new();
            for &(uid, cid) in total_debit.keys().chain(total_credit.keys()) {
                if uid == uid1 || uid == uid2 { cids.insert(cid); }
            }

            for cid in cids {
                let u1_td  = total_debit .get(&(uid1, cid)).copied().unwrap_or(0);
                let u1_tc  = total_credit.get(&(uid1, cid)).copied().unwrap_or(0);
                // u1_dfo = sum of (uid1 owns, uid2 is participant) expense portions
                let u1_dfo = debit_for_other .get(&(uid1, uid2, cid)).copied().unwrap_or(0);
                let u1_cfo = credit_for_other.get(&(uid1, uid2, cid)).copied().unwrap_or(0);
                let u1_tfo = u1_dfo + u1_cfo;

                let u2_td  = total_debit .get(&(uid2, cid)).copied().unwrap_or(0);
                let u2_tc  = total_credit.get(&(uid2, cid)).copied().unwrap_or(0);
                // u2_dfo = sum of (uid2 owns, uid1 is participant) expense portions
                let u2_dfo = debit_for_other .get(&(uid2, uid1, cid)).copied().unwrap_or(0);
                let u2_cfo = credit_for_other.get(&(uid2, uid1, cid)).copied().unwrap_or(0);
                let u2_tfo = u2_dfo + u2_cfo;

                if u1_td == 0 && u1_tc == 0 && u2_td == 0 && u2_tc == 0 {
                    continue;
                }

                // net > 0 means uid1 owes uid2; net < 0 means uid2 owes uid1.
                let net = u1_tfo - u2_tfo;
                let (debtor, creditor, net_amount) = if net > 0 {
                    (user_names.get(&uid1).cloned().unwrap_or_default(),
                     user_names.get(&uid2).cloned().unwrap_or_default(), net)
                } else if net < 0 {
                    (user_names.get(&uid2).cloned().unwrap_or_default(),
                     user_names.get(&uid1).cloned().unwrap_or_default(), -net)
                } else {
                    (String::new(), String::new(), 0)
                };

                let sym = currency_symbols.get(&cid).cloned().unwrap_or_default();
                result.push(UserPairBalance {
                    user1_name:             user_names.get(&uid1).cloned().unwrap_or_default(),
                    user1_total_debit_cents:      u1_td,
                    user1_total_credit_cents:     u1_tc,
                    user1_debit_for_other_cents:  u1_dfo,
                    user1_credit_for_other_cents: u1_cfo,
                    user1_total_for_other_cents:  u1_tfo,
                    user2_name:             user_names.get(&uid2).cloned().unwrap_or_default(),
                    user2_total_debit_cents:      u2_td,
                    user2_total_credit_cents:     u2_tc,
                    user2_debit_for_other_cents:  u2_dfo,
                    user2_credit_for_other_cents: u2_cfo,
                    user2_total_for_other_cents:  u2_tfo,
                    debtor,
                    creditor,
                    net_amount_cents: net_amount,
                    currency_symbol: sym,
                });
            }
        }
    }
    Ok(result)
}

/// Compute the top-10 spending categories (by absolute amount) across all complete
/// transactions in the default currency. Only spending (negative amounts) counts: income
/// and refunds are left out. Returns parallel `(labels, totals in cents)` vectors for Chart.js.
async fn compute_chart_data(db: &DbPool, currency_id: i64) -> AppResult<(Vec<String>, Vec<i64>)> {
    let by_category: Vec<(Option<String>, Option<i64>)> = sqlx::query_as(
        r#"
        SELECT COALESCE(c.name, 'Non catégorisé') AS category, SUM(ABS(t.amount_cents)) AS total
        FROM transactions t
        LEFT JOIN categories c ON t.category_id = c.id
        JOIN transaction_status s ON t.status_id = s.id
        WHERE t.amount_cents < 0 AND s.name = 'complete' AND t.currency_id = ?
        GROUP BY c.name
        ORDER BY total DESC
        LIMIT 10
        "#
    )
    .bind(currency_id)
    .fetch_all(db)
    .await?;

    let labels = by_category
        .iter()
        .map(|(cat, _)| cat.clone().unwrap_or_else(|| "Non catégorisé".into()))
        .collect();
    let totals = by_category
        .iter()
        .map(|(_, tot)| tot.unwrap_or(0))
        .collect();
    Ok((labels, totals))
}

/// GET / — full home page (initial render, includes pre-rendered partials for SSR).
pub async fn get_home(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> AppResult<Html<String>> {
    let user_id = super::get_user_id(&jar)?;
    let mut ctx = base_context(&jar, &state.db, "/").await?;

    let (currency_id, currency) = home_currency(&state.db).await?;
    let pair_balances = compute_balances(&state.db, currency_id).await?;
    let (category_labels, category_totals) = compute_chart_data(&state.db, currency_id).await?;

    ctx.insert("currency", &currency);
    insert_stats(&mut ctx, &state.db, user_id).await?;
    ctx.insert("pair_balances", &pair_balances);
    ctx.insert("category_labels", &category_labels);
    ctx.insert("category_totals", &category_totals);

    let html = state.tera.render("pages/home/home.html", &ctx)?;
    Ok(Html(html))
}

/// GET /home/balances — partial for the balances card, refreshed by SSE.
pub async fn get_balances_partial(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> AppResult<Html<String>> {
    super::get_user_id(&jar)?;
    let (currency_id, currency) = home_currency(&state.db).await?;
    let pair_balances = compute_balances(&state.db, currency_id).await?;
    let mut ctx = tera::Context::new();
    ctx.insert("pair_balances", &pair_balances);
    ctx.insert("currency", &currency);
    let html = state.tera.render("pages/home/_balances.html", &ctx)?;
    Ok(Html(html))
}

/// The stat counters shown in `_stats_row.html`.
async fn insert_stats(ctx: &mut tera::Context, db: &crate::db::DbPool, user_id: i64) -> AppResult<()> {
    let total_transactions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transactions")
        .fetch_one(db)
        .await?;
    let total_files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM imported_files")
    .fetch_one(db)
    .await?;
    let pending_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transactions t \
         JOIN transaction_status s ON t.status_id = s.id \
         WHERE s.name IN ('pending', 'broken') AND t.owner_id = ?"
    )
    .bind(user_id)
    .fetch_one(db)
    .await?;
    ctx.insert("total_transactions", &total_transactions);
    ctx.insert("total_files", &total_files);
    ctx.insert("pending_count", &pending_count);
    Ok(())
}

/// GET /home/stats-row — partial for the stat counters at the top of the home page.
pub async fn get_stats_row(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> AppResult<Html<String>> {
    let user_id = super::get_user_id(&jar)?;
    let mut ctx = tera::Context::new();
    insert_stats(&mut ctx, &state.db, user_id).await?;
    let html = state.tera.render("pages/home/_stats_row.html", &ctx)?;
    Ok(Html(html))
}

/// GET /home/chart-part — partial for the doughnut chart section, refreshed by SSE.
pub async fn get_chart_part(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> AppResult<Html<String>> {
    super::get_user_id(&jar)?;
    let (currency_id, currency) = home_currency(&state.db).await?;
    let (category_labels, category_totals) = compute_chart_data(&state.db, currency_id).await?;
    let mut ctx = tera::Context::new();
    ctx.insert("currency", &currency);
    ctx.insert("category_labels", &category_labels);
    ctx.insert("category_totals", &category_totals);
    let html = state.tera.render("pages/home/_chart_part.html", &ctx)?;
    Ok(Html(html))
}

#[cfg(test)]
mod tests {
    use super::{compute_balances, compute_chart_data};
    use crate::test_support::*;
    use axum::extract::State;

    async fn body(html: crate::error::AppResult<axum::response::Html<String>>) -> String {
        html.unwrap().0
    }

    /// Alice pays 100 € shared 50/50, Bob pays 30 € entirely for Alice, Alice receives
    /// 20 € shared 50/50: Bob owes Alice 50 − 30 − 10 = 10 €.
    #[tokio::test]
    async fn who_owes_whom() {
        let app = test_app().await;
        let db = &app.state.db;
        let alice = add_user(db, "Alice").await;
        let bob = add_user(db, "Bob").await;

        let dinner = add_transaction(db, NewTransaction::complete(alice, "2026-01-05", -10000, EUR)).await;
        add_shares(db, dinner, &[(alice, 50.0), (bob, 50.0)]).await;
        let gift = add_transaction(db, NewTransaction::complete(bob, "2026-01-06", -3000, EUR)).await;
        add_shares(db, gift, &[(alice, 100.0)]).await;
        let refund = add_transaction(db, NewTransaction::complete(alice, "2026-01-07", 2000, EUR)).await;
        add_shares(db, refund, &[(alice, 50.0), (bob, 50.0)]).await;
        // Not counted: still pending, or in another currency than the default (EUR).
        let pending = add_transaction(db, NewTransaction { status: 1, ..NewTransaction::complete(alice, "2026-01-08", -99900, EUR) }).await;
        add_shares(db, pending, &[(bob, 100.0)]).await;
        let other = add_transaction(db, NewTransaction::complete(alice, "2026-01-09", -88800, USD)).await;
        add_shares(db, other, &[(bob, 100.0)]).await;

        let balances = compute_balances(db, EUR).await.unwrap();
        assert_eq!(balances.len(), 1);
        let b = &balances[0];
        assert_eq!((b.debtor.as_str(), b.creditor.as_str(), b.net_amount_cents), ("Bob", "Alice", 1000));
        assert_eq!(b.currency_symbol, "€");
        // Alice: −100 paid, +20 received; Bob: −30 paid.
        assert_eq!((b.user1_total_debit_cents, b.user1_total_credit_cents, b.user2_total_debit_cents), (-10000, 2000, -3000));
    }

    #[tokio::test]
    async fn balanced_when_even() {
        let app = test_app().await;
        let db = &app.state.db;
        let alice = add_user(db, "Alice").await;
        let bob = add_user(db, "Bob").await;
        let a = add_transaction(db, NewTransaction::complete(alice, "2026-01-05", -4000, EUR)).await;
        add_shares(db, a, &[(alice, 50.0), (bob, 50.0)]).await;
        let b = add_transaction(db, NewTransaction::complete(bob, "2026-01-06", -4000, EUR)).await;
        add_shares(db, b, &[(alice, 50.0), (bob, 50.0)]).await;

        let balances = compute_balances(db, EUR).await.unwrap();
        assert_eq!(balances[0].net_amount_cents, 0);
        assert_eq!(balances[0].debtor, "");
    }

    /// The chart counts spending only, per category, in the default currency.
    #[tokio::test]
    async fn chart_counts_spending_only() {
        let app = test_app().await;
        let db = &app.state.db;
        let alice = add_user(db, "Alice").await;
        // Category 1 = Alimentation, 10 = Revenus (migration 001).
        add_transaction(db, NewTransaction::complete(alice, "2026-01-05", -1250, EUR)).await;
        add_transaction(db, NewTransaction::complete(alice, "2026-01-06", -750, EUR)).await;
        add_transaction(db, NewTransaction { category: Some(10), ..NewTransaction::complete(alice, "2026-01-07", 300000, EUR) }).await;
        add_transaction(db, NewTransaction::complete(alice, "2026-01-08", -5000, USD)).await;

        let (labels, totals) = compute_chart_data(db, EUR).await.unwrap();
        assert_eq!(labels, vec!["Alimentation".to_string()]);
        assert_eq!(totals, vec![2000]);
    }

    /// Every portion is rounded to the cent: 10.01 € shared 50/50 → Bob owes 5.01 € (half
    /// a cent rounds away from zero); 100 € split 33.33 / 33.33 / 33.34 → 33.33 € each.
    #[tokio::test]
    async fn portions_are_rounded_to_the_cent() {
        let app = test_app().await;
        let db = &app.state.db;
        let alice = add_user(db, "Alice").await;
        let bob = add_user(db, "Bob").await;
        let carol = add_user(db, "Carol").await;
        let coffee = add_transaction(db, NewTransaction::complete(alice, "2026-01-05", -1001, EUR)).await;
        add_shares(db, coffee, &[(alice, 50.0), (bob, 50.0)]).await;
        let dinner = add_transaction(db, NewTransaction::complete(carol, "2026-01-06", -10000, EUR)).await;
        add_shares(db, dinner, &[(alice, 33.33), (bob, 33.33), (carol, 33.34)]).await;

        let balances = compute_balances(db, EUR).await.unwrap();
        let owed = |debtor: &str, creditor: &str| {
            balances.iter().find(|b| b.debtor == debtor && b.creditor == creditor).map(|b| b.net_amount_cents)
        };
        assert_eq!(owed("Bob", "Alice"), Some(501));
        assert_eq!(owed("Alice", "Carol"), Some(3333));
        assert_eq!(owed("Bob", "Carol"), Some(3333));
    }

    /// The balances card and the chart show the cents as decimals.
    #[tokio::test]
    async fn home_shows_amounts_as_decimals() {
        let app = test_app_with_templates().await;
        let db = &app.state.db;
        let alice = add_user(db, "Alice").await;
        let bob = add_user(db, "Bob").await;
        let t = add_transaction(db, NewTransaction::complete(alice, "2026-01-05", -1001, EUR)).await;
        add_shares(db, t, &[(alice, 50.0), (bob, 50.0)]).await;
        let jar = || jar_for(&app.state, alice);

        let html = body(super::get_balances_partial(State(app.state.clone()), jar()).await).await;
        assert!(html.contains("5.01 €"), "{html}");
        assert!(html.contains("−10.01 €"), "{html}");

        // Chart data stays in cents; the tooltip divides by 100.
        let html = body(super::get_chart_part(State(app.state.clone()), jar()).await).await;
        assert!(html.contains("[1001]"), "{html}");
        assert!(html.contains("c.parsed / 100"), "{html}");
    }
}
