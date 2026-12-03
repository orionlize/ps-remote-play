// SPDX-License-Identifier: AGPL-3.0-only
//! One file per screen of the design canvas. Each adds a `render_*` method
//! to `AppView`, which picks the screen in `app.rs`.

pub(crate) mod about;
mod connecting;
mod diagnostics;
mod gateway;
mod hosts;
mod pair;
mod relay;
mod report;
mod reports;
mod settings;
pub mod stream;

pub(crate) use diagnostics::{local_date, local_time_of_day, tilde};
