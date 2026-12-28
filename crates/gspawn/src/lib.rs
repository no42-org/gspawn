/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The gspawn agent library.

pub mod account_link;
pub mod agent;
pub mod artifacts;
pub mod beneath;
mod broker_http;
pub mod config;
pub mod console;
pub mod containers;
pub mod down;
pub mod enroll;
mod hex;
pub mod host;
pub mod link;
pub mod logins;
pub mod packages;
mod printable;
pub mod servers;
pub mod service;
pub mod status;
pub mod store;
pub mod tls;
pub mod up;
pub mod uploads;

#[cfg(test)]
mod test_dirs;
#[cfg(test)]
mod test_logs;
