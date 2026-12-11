//! The dashboard: the terminal port its screens draw through and read keys from.

#![allow(
    dead_code,
    reason = "the dashboard's seams land before `dashboard::run` calls them"
)]

pub(crate) mod terminal;
