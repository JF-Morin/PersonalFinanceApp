pub mod bnp_paribas;
pub mod credit_mutuel;
pub mod lopdf_text;

use crate::models::ParsedTransaction;
use anyhow::Result;
use regex::Regex;

pub trait BankParser: Send + Sync {
    fn bank_id(&self) -> i64;
    fn bank_name(&self) -> &str;
    /// ISO 4217 code of the currency the statements are in (e.g. "EUR"). Imported
    /// amounts are stored in it, then converted to the default currency if it differs.
    fn currency_code(&self) -> &str;
    fn detect(&self, text: &str) -> bool;
    fn parse(&self, text: &str) -> Result<Vec<ParsedTransaction>>;
    /// Optional: parse directly from positioned text items extracted via lopdf.
    /// Return None to fall back to the text-based path.
    fn parse_positioned(
        &self,
        _items: &[lopdf_text::TextItem],
    ) -> Option<Result<Vec<ParsedTransaction>>> {
        None
    }
    /// Optional: detect from positioned items. Return None to fall back to text.
    fn detect_positioned(&self, _items: &[lopdf_text::TextItem]) -> Option<bool> {
        None
    }
    /// Return true to use lopdf-positioned extraction as the primary parse path.
    /// When true, `safe_detect_and_parse` skips pdf_extract and calls parse_positioned
    /// directly, which allows debit/credit detection via column X coordinates.
    fn prefers_positioned(&self) -> bool {
        false
    }
    /// Extract (opening_balance, closing_balance) in cents from the statement text.
    /// Returns None if the lines cannot be found — validation is skipped in that case.
    fn extract_balances(&self, text: &str) -> Option<(i64, i64)> {
        extract_statement_balances(text)
    }
}

/// Shared balance extractor — works for both BNP Paribas and Crédit Mutuel.
/// Finds lines like:
///   "SOLDE CREDITEUR AU 26.12.2025       3 930,65"
///   "SOLDE CREDITEUR AU 30/04/2026       11.171,17"
///   "Réf : 005 SOLDE CREDITEUR AU 01/06/2026       16.368,49"
/// Returns the first balance as the opening balance and the last as the closing balance,
/// in cents.
pub fn extract_statement_balances(text: &str) -> Option<(i64, i64)> {
    let re = Regex::new(
        r"(?i)SOLDE\s+(CR[EÉ]DITEUR|D[EÉ]BITEUR)\s+AU\s+[\d./]+\s+([\d\s.\x{00A0}]+,\d{2})",
    )
    .ok()?;

    let mut balances: Vec<i64> = Vec::new();
    for cap in re.captures_iter(text) {
        // "DEBITEUR" or "DÉBITEUR" (the other choice of the regex is CRÉDITEUR).
        let is_debit = cap[1].to_uppercase().starts_with('D');
        if let Some(amount) = parse_european_amount(cap[2].trim()) {
            balances.push(if is_debit { -amount } else { amount });
        }
    }

    if balances.len() >= 2 {
        tracing::debug!(
            opening = %balances[0],
            closing = %balances.last().unwrap(),
            "Balance lines found"
        );
        Some((balances[0], *balances.last().unwrap()))
    } else {
        tracing::debug!(found = balances.len(), "Not enough balance lines for validation");
        None
    }
}

/// Validate that the sum of parsed transaction amounts matches the
/// difference between the closing and opening balances (exactly, in cents).
/// Returns Err if validation fails; Ok if it passes or balances are not found.
fn validate_balance(
    bank: &str,
    transactions: &[ParsedTransaction],
    start_bal: i64,
    end_bal: i64,
) -> Result<()> {
    use crate::currency::format_cents;
    let transaction_sum: i64 = transactions.iter().map(|t| t.amount_cents).sum();
    let expected = end_bal - start_bal;
    let error = (transaction_sum - expected).abs();

    tracing::info!(
        bank        = %bank,
        start_bal   = %format_cents(start_bal),
        end_bal     = %format_cents(end_bal),
        transaction_sum = %format_cents(transaction_sum),
        expected    = %format_cents(expected),
        error       = %format_cents(error),
        "Balance validation"
    );

    if error != 0 {
        anyhow::bail!(
            "Validation du solde échouée :\n\
             • Somme des transactions analysées : {} €\n\
             • Variation de solde attendue (solde final − solde initial) : {} €\n\
             • Écart : {} €\n\n\
             Le fichier n'a pas été sauvegardé. Vérifiez que le relevé est complet et non tronqué.",
            format_cents(transaction_sum),
            format_cents(expected),
            format_cents(error)
        );
    }
    Ok(())
}

pub fn all_parsers() -> Vec<Box<dyn BankParser>> {
    vec![
        Box::new(bnp_paribas::BnpParibasParser),
        Box::new(credit_mutuel::CreditMutuelParser),
    ]
}

/// What a parser read from a statement.
#[derive(Debug)]
pub struct ParsedStatement {
    pub bank_id: i64,
    pub bank_name: String,
    /// ISO code of the statement's currency (`BankParser::currency_code`).
    pub currency_code: String,
    pub transactions: Vec<ParsedTransaction>,
}

impl ParsedStatement {
    fn new(parser: &dyn BankParser, transactions: Vec<ParsedTransaction>) -> Self {
        ParsedStatement {
            bank_id: parser.bank_id(),
            bank_name: parser.bank_name().to_string(),
            currency_code: parser.currency_code().to_string(),
            transactions,
        }
    }
}

/// Auto-detect the bank from PDF text and parse the statement.
pub fn detect_and_parse(text: &str) -> Result<ParsedStatement> {
    for parser in all_parsers() {
        tracing::debug!(parser = %parser.bank_name(), "Trying parser");
        if parser.detect(text) {
            tracing::info!(bank = %parser.bank_name(), "Parser matched, parsing transactions");
            let transactions = parser.parse(text)?;
            tracing::info!(
                bank         = %parser.bank_name(),
                transactions = %transactions.len(),
                "Parsing complete"
            );
            if let Some((start_bal, end_bal)) = parser.extract_balances(text) {
                validate_balance(parser.bank_name(), &transactions, start_bal, end_bal)?;
            }
            return Ok(ParsedStatement::new(parser.as_ref(), transactions));
        }
    }
    tracing::warn!("No parser matched the uploaded document");
    anyhow::bail!("Aucun parser disponible pour ce document")
}

/// Detect and parse using positioned text items (lopdf fallback path).
pub fn detect_and_parse_positioned(
    items: &[lopdf_text::TextItem],
) -> Result<ParsedStatement> {
    for parser in all_parsers() {
        let detected = parser
            .detect_positioned(items)
            .unwrap_or_else(|| {
                // Fallback: build plain text from items and use text-based detect
                let text = lopdf_text::items_to_text(items, 5.0);
                parser.detect(&text)
            });

        if detected {
            tracing::info!(bank = %parser.bank_name(), "Parser matched via positioned items");
            if let Some(result) = parser.parse_positioned(items) {
                let transactions = result?;
                tracing::info!(
                    bank         = %parser.bank_name(),
                    transactions = %transactions.len(),
                    "Positioned parse complete"
                );
                let text_for_validation = lopdf_text::items_to_text(items, 5.0);
                if let Some((start_bal, end_bal)) = parser.extract_balances(&text_for_validation) {
                    validate_balance(parser.bank_name(), &transactions, start_bal, end_bal)?;
                }
                return Ok(ParsedStatement::new(parser.as_ref(), transactions));
            }
            // Parser detected but has no positioned implementation — fall back to text
            let text = lopdf_text::items_to_text(items, 5.0);
            let transactions = parser.parse(&text)?;
            if let Some((start_bal, end_bal)) = parser.extract_balances(&text) {
                validate_balance(parser.bank_name(), &transactions, start_bal, end_bal)?;
            }
            return Ok(ParsedStatement::new(parser.as_ref(), transactions));
        }
    }
    anyhow::bail!("Aucun parser disponible pour ce document")
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Parse a European-formatted amount string like "1 234,56" or "1.234,56" into cents.
pub fn parse_european_amount(s: &str) -> Option<i64> {
    // `.` is the thousands separator here; `,` the decimal one.
    crate::currency::parse_cents(&s.replace('.', ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(amount_cents: i64) -> ParsedTransaction {
        ParsedTransaction {
            date: "2026-01-05".into(),
            transaction_date: "2026-01-05".into(),
            operation: "CB".into(),
            amount_cents,
            parse_note: None,
        }
    }

    /// Statement amounts are decimal text, read digit by digit into cents.
    #[test]
    fn european_amounts_are_read_into_cents() {
        assert_eq!(parse_european_amount("43,38"), Some(4338));
        assert_eq!(parse_european_amount("0,05"), Some(5));
        assert_eq!(parse_european_amount("1 234,56"), Some(123456));
        assert_eq!(parse_european_amount("1.234,56"), Some(123456));
        assert_eq!(parse_european_amount("1\u{a0}234,56"), Some(123456));
        assert_eq!(parse_european_amount("12.345.678,90"), Some(1234567890));
        // Not exact as floats (0.29 × 100 = 28.999…): exact here.
        assert_eq!(parse_european_amount("0,29"), Some(29));
        assert_eq!(parse_european_amount("1,005"), None);
        assert_eq!(parse_european_amount("abc"), None);
    }

    #[test]
    fn statement_balances_are_in_cents() {
        let text = "SOLDE CREDITEUR AU 26.12.2025       3 930,65\n\
                    02/01/2026 CB CAFE 3,50\n\
                    SOLDE DEBITEUR AU 30/01/2026       1.171,17\n";
        assert_eq!(extract_statement_balances(text), Some((393065, -117117)));
        // With the accent too.
        let text = "SOLDE CRÉDITEUR AU 01/01/2026 10,00\nSOLDE DÉBITEUR AU 31/01/2026 0,50";
        assert_eq!(extract_statement_balances(text), Some((1000, -50)));
        assert_eq!(extract_statement_balances("SOLDE CREDITEUR AU 01/01/2026 10,00"), None);
    }

    /// The parsed lines must add up to the balance change exactly: one cent off refuses
    /// the file, and many small lines never drift.
    #[test]
    fn balance_check_is_exact_to_the_cent() {
        let lines = [line(-4338), line(12988), line(-602)];
        assert!(validate_balance("Test", &lines, 100000, 108048).is_ok());
        let err = validate_balance("Test", &lines, 100000, 108049).unwrap_err().to_string();
        assert!(err.contains("Écart : 0.01 €"), "{err}");
        assert!(err.contains("80.48 €") && err.contains("80.49 €"), "{err}");

        let coffees = vec![line(-29); 1000];
        assert!(validate_balance("Test", &coffees, 0, -29000).is_ok());
        assert!(validate_balance("Test", &coffees, 0, -29001).is_err());
    }
}
