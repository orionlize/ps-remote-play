// SPDX-License-Identifier: AGPL-3.0-only
//! The protocol between the home gateway and its clients (FR-NET-05,
//! FR-NET-06): the media datagrams (`wire`) with packet-level FEC (`fec`)
//! and deadline-bound repair (`video`), the small channels (`stream`),
//! bandwidth estimation (`bwe`), the control requests and in-stream
//! messages (`api`), and the client's end of a stream (`link`).
//!
//! Nothing here knows about the console; the gateway feeds it frames and
//! the client decodes what comes out.

pub mod annexb;
pub mod api;
pub mod bwe;
pub mod fec;
pub mod link;
pub mod stream;
pub mod video;
pub mod wire;
