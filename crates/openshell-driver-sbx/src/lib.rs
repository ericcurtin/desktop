// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Docker Sandboxes (sbx) compute driver.
//!
//! Each `OpenShell` sandbox is an sbx microVM running the stock
//! `openshell-sandbox` runtime, supervised by a stock `openshell-supervisor`
//! on the host. See the crate README for the design and its limits.

#![allow(clippy::result_large_err)]

pub mod boundary;
pub mod config;
pub mod driver;
mod guest;
pub mod names;
pub mod request;
pub mod sbx;
pub mod service;
pub mod supervisor;

#[cfg(test)]
mod fake;

pub use config::SbxConfig;
pub use driver::SbxDriver;
pub use service::ComputeDriverService;
