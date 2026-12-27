//! Spreadsheet and delimited data codecs shared by file operations.
use rillsql_i18n as i18n;

pub mod parse;
pub mod xlsx;

#[cfg(test)]
mod formats_tests;
