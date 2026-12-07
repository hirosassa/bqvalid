use std::{cmp::Ord, fmt::Display};

/// Where a CTE column's `SELECT` item sits in the source, for autofix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SelectItem {
    /// Name of the CTE whose select list holds the item.
    pub cte: String,
    /// Position of the item in the CTE's select list.
    pub index: usize,
}

/// Represents a column in a SQL query
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub table_name: Option<String>,
    pub column_name: String,
    /// Original column name before alias (if aliased)
    /// e.g., "column1" for "column1 AS unique_id"
    pub original_column_name: Option<String>,
    pub row: usize,
    pub col: usize,
    /// The select item that defines this column. `None` for columns that have
    /// no item of their own, such as those expanded from `SELECT *`.
    pub select_item: Option<SelectItem>,
}

impl ColumnInfo {
    // Note: While this function could technically be declared as `const fn`,
    // it cannot be called in const contexts because it takes `String` parameters
    // which require non-const operations like `to_string()` to construct.
    #[allow(
        clippy::missing_const_for_fn,
        reason = "takes String params requiring non-const construction; cannot be const-called"
    )]
    pub fn new(
        table_name: Option<String>,
        column_name: String,
        original_column_name: Option<String>,
        row: usize,
        col: usize,
    ) -> Self {
        Self {
            table_name,
            column_name,
            original_column_name,
            row: row.saturating_add(1),
            col: col.saturating_add(1),
            select_item: None,
        }
    }

    #[must_use]
    pub fn with_select_item(mut self, item: SelectItem) -> Self {
        self.select_item = Some(item);
        self
    }
}

impl Display for ColumnInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let table_name = self.table_name.as_deref().unwrap_or_default();
        write!(
            f,
            "{}:{}:{}:{}",
            table_name, self.column_name, self.row, self.col
        )
    }
}

impl PartialOrd for ColumnInfo {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ColumnInfo {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Tie-break on every field `PartialEq` compares so the order stays consistent
        // with `Eq` and doesn't depend on HashMap iteration order.
        self.row
            .cmp(&other.row)
            .then_with(|| self.col.cmp(&other.col))
            .then_with(|| self.table_name.cmp(&other.table_name))
            .then_with(|| self.column_name.cmp(&other.column_name))
            .then_with(|| self.original_column_name.cmp(&other.original_column_name))
            .then_with(|| self.select_item.cmp(&other.select_item))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]
mod tests {
    use super::*;

    #[test]
    fn test_column_info_creation() {
        let col = ColumnInfo::new(Some("table1".to_string()), "col1".to_string(), None, 0, 0);

        assert_eq!(col.table_name, Some("table1".to_string()));
        assert_eq!(col.column_name, "col1");
        assert_eq!(col.row, 1); // 0-indexed to 1-indexed
        assert_eq!(col.col, 1);
    }

    #[test]
    fn test_column_info_ordering() {
        let col1 = ColumnInfo::new(Some("t1".to_string()), "c1".to_string(), None, 1, 5);
        let col2 = ColumnInfo::new(Some("t1".to_string()), "c2".to_string(), None, 1, 10);
        let col3 = ColumnInfo::new(Some("t1".to_string()), "c3".to_string(), None, 2, 5);

        assert!(col1 < col2);
        assert!(col2 < col3);
    }

    #[test]
    fn test_column_info_ordering_is_independent_of_input_order_on_position_ties() {
        // Same (row, col) happens for nodes without a byte range or `*` expansion.
        let cols = [
            ColumnInfo::new(Some("b".to_string()), "x".to_string(), None, 0, 0),
            ColumnInfo::new(Some("a".to_string()), "y".to_string(), None, 0, 0),
            ColumnInfo::new(Some("a".to_string()), "x".to_string(), None, 0, 0),
            ColumnInfo::new(None, "z".to_string(), None, 0, 0),
            ColumnInfo::new(
                Some("a".to_string()),
                "x".to_string(),
                Some("orig".to_string()),
                0,
                0,
            ),
        ];

        let mut expected = cols.to_vec();
        expected.sort();

        let n = cols.len();
        for rot in 0..n {
            for reversed in [false, true] {
                let mut input: Vec<_> = cols.iter().cloned().cycle().skip(rot).take(n).collect();
                if reversed {
                    input.reverse();
                }
                input.sort();
                assert_eq!(input, expected);
            }
        }
    }

    #[test]
    fn test_column_info_ordering_consistent_with_eq() {
        let a = ColumnInfo::new(Some("t".to_string()), "c".to_string(), None, 0, 0);
        let b = ColumnInfo::new(Some("t".to_string()), "d".to_string(), None, 0, 0);

        assert_ne!(a.cmp(&b), std::cmp::Ordering::Equal);
        assert_eq!(a.cmp(&a.clone()), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_column_info_display() {
        let col = ColumnInfo::new(
            Some("users".to_string()),
            "user_id".to_string(),
            None,
            5,
            10,
        );

        assert_eq!(format!("{}", col), "users:user_id:6:11");
    }
}
