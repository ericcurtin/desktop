// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! An in-memory sbx for the unit tests.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use crate::sbx::{
    CreateOptions, ExecOutput, PublishedPort, Sbx, SbxError, SbxInspect, SbxListing, SbxState,
    create_args,
};

struct FakeSandbox {
    id: String,
    running: bool,
    /// guest port -> host port (0 while stopped)
    published: BTreeMap<u16, u16>,
}

struct State {
    sandboxes: BTreeMap<String, FakeSandbox>,
    calls: Vec<String>,
    exec_result: ExecOutput,
    failures: HashMap<&'static str, SbxError>,
    next_port: u16,
}

pub struct FakeSbx {
    state: Mutex<State>,
}

impl Default for FakeSbx {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                sandboxes: BTreeMap::new(),
                calls: Vec::new(),
                exec_result: ExecOutput::default(),
                failures: HashMap::new(),
                next_port: 40001,
            }),
        }
    }
}

impl FakeSbx {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn add(&self, name: &str, id: &str, running: bool) {
        self.state().sandboxes.insert(
            name.to_string(),
            FakeSandbox {
                id: id.to_string(),
                running,
                published: BTreeMap::new(),
            },
        );
    }

    pub fn names(&self) -> Vec<String> {
        self.state().sandboxes.keys().cloned().collect()
    }

    pub fn is_running(&self, name: &str) -> Option<bool> {
        self.state().sandboxes.get(name).map(|s| s.running)
    }

    pub fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    /// What every later `exec` returns.
    pub fn set_exec_result(&self, code: i32, stdout: &str, stderr: &str) {
        self.state().exec_result = ExecOutput {
            code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        };
    }

    /// Make the next call of `operation` fail once.
    pub fn fail_next(&self, operation: &'static str, error: SbxError) {
        self.state().failures.insert(operation, error);
    }

    fn enter(&self, operation: &'static str, call: String) -> Result<(), SbxError> {
        let mut state = self.state();
        state.calls.push(call);
        state.failures.remove(operation).map_or(Ok(()), Err)
    }
}

fn missing(name: &str) -> SbxError {
    SbxError::NotFound(name.to_string())
}

#[tonic::async_trait]
impl Sbx for FakeSbx {
    async fn list(&self) -> Result<Vec<SbxListing>, SbxError> {
        let failure = self.state().failures.remove("list");
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(self
            .state()
            .sandboxes
            .iter()
            .map(|(name, sandbox)| SbxListing {
                name: name.clone(),
                id: sandbox.id.clone(),
                state: if sandbox.running {
                    SbxState::Running
                } else {
                    SbxState::Stopped
                },
            })
            .collect())
    }

    async fn inspect(&self, name: &str) -> Result<SbxInspect, SbxError> {
        let failure = self.state().failures.remove("inspect");
        if let Some(error) = failure {
            return Err(error);
        }
        let state = self.state();
        let sandbox = state.sandboxes.get(name).ok_or_else(|| missing(name))?;
        Ok(SbxInspect {
            name: name.to_string(),
            id: sandbox.id.clone(),
            state: if sandbox.running {
                SbxState::Running
            } else {
                SbxState::Stopped
            },
            image_digest: format!("sha256:fake-{}", sandbox.id),
        })
    }

    async fn create(&self, options: &CreateOptions) -> Result<(), SbxError> {
        self.enter(
            "create",
            format!("create {}", create_args(options)[2..].join(" ")),
        )?;
        let mut state = self.state();
        if state.sandboxes.contains_key(&options.name) {
            return Err(SbxError::AlreadyExists(options.name.clone()));
        }
        let id = format!("sbx-id-{}", state.sandboxes.len() + 1);
        state.sandboxes.insert(
            options.name.clone(),
            FakeSandbox {
                id,
                running: true,
                published: BTreeMap::new(),
            },
        );
        Ok(())
    }

    async fn start(&self, name: &str) -> Result<(), SbxError> {
        self.enter("start", format!("start {name}"))?;
        let mut state = self.state();
        let State {
            sandboxes,
            next_port,
            ..
        } = &mut *state;
        let sandbox = sandboxes.get_mut(name).ok_or_else(|| missing(name))?;
        sandbox.running = true;
        for host in sandbox.published.values_mut() {
            *host = *next_port;
            *next_port += 1;
        }
        Ok(())
    }

    async fn stop(&self, name: &str) -> Result<(), SbxError> {
        self.enter("stop", format!("stop {name}"))?;
        let mut state = self.state();
        let sandbox = state.sandboxes.get_mut(name).ok_or_else(|| missing(name))?;
        sandbox.running = false;
        for host in sandbox.published.values_mut() {
            *host = 0;
        }
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<(), SbxError> {
        self.enter("remove", format!("rm {name}"))?;
        self.state()
            .sandboxes
            .remove(name)
            .map(drop)
            .ok_or_else(|| missing(name))
    }

    async fn exec(
        &self,
        name: &str,
        account: &str,
        argv: &[String],
    ) -> Result<ExecOutput, SbxError> {
        self.enter("exec", format!("exec {account} {}", argv.join(" ")))?;
        let state = self.state();
        if !state.sandboxes.contains_key(name) {
            return Err(missing(name));
        }
        Ok(state.exec_result.clone())
    }

    async fn copy_in(&self, local: &Path, name: &str, dest: &str) -> Result<(), SbxError> {
        self.enter("cp", format!("cp {} -> {name}:{dest}", local.display()))?;
        if self.state().sandboxes.contains_key(name) {
            Ok(())
        } else {
            Err(missing(name))
        }
    }

    async fn publish(&self, name: &str, guest_port: u16) -> Result<(), SbxError> {
        self.enter("publish", format!("publish {name} {guest_port}"))?;
        let mut state = self.state();
        let host = state.next_port;
        state.next_port += 1;
        let sandbox = state.sandboxes.get_mut(name).ok_or_else(|| missing(name))?;
        sandbox.running = true;
        sandbox.published.insert(guest_port, host);
        Ok(())
    }

    async fn ports(&self, name: &str) -> Result<Vec<PublishedPort>, SbxError> {
        let failure = self.state().failures.remove("ports");
        if let Some(error) = failure {
            return Err(error);
        }
        let state = self.state();
        let sandbox = state.sandboxes.get(name).ok_or_else(|| missing(name))?;
        Ok(sandbox
            .published
            .iter()
            .map(|(guest, host)| PublishedPort {
                host_ip: "127.0.0.1".to_string(),
                host_port: *host,
                sandbox_port: *guest,
                protocol: "tcp4".to_string(),
            })
            .collect())
    }
}
