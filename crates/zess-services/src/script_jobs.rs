use std::collections::HashMap;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::{NativeServices, QueryDrop, QueryPoll, QueryRequest, QueryTask, script_query, string};

/// Jobs started by one script runtime.
#[derive(Default)]
pub struct ScriptJobs {
    active: HashMap<u64, QueryTask>,
}

impl ScriptJobs {
    pub(super) fn start(&mut self, services: &mut NativeServices, args: &Value) -> Result<Value> {
        let handle = services.allocate_handle();
        let operation = string(args, "operation")?;
        let empty = json!({});
        let argument = args.get("argument").unwrap_or(&empty);
        let request = script_query::read(operation, argument)?;
        if matches!(
            request,
            QueryRequest::List { .. } | QueryRequest::Preview { .. }
        ) && argument["refresh"] == true
        {
            services.invalidate_fs();
        }
        let task = services.start_query_with_handle(request, handle, QueryDrop::CancelScriptJob)?;
        self.active.insert(handle, task);
        Ok(json!({"handle": handle}))
    }

    pub(super) fn poll(&mut self, services: &mut NativeServices, args: &Value) -> Result<Value> {
        let handle = script_handle(services, args)?;
        let Some(task) = self.active.get_mut(&handle) else {
            bail!("unknown or completed job handle");
        };
        services.allocate_handle();
        let result = services.poll_query(task);
        if !matches!(result, Ok(QueryPoll::Pending)) {
            self.active.remove(&handle);
        }
        Ok(result?.into_value(handle))
    }

    pub(super) fn cancel(&mut self, services: &mut NativeServices, args: &Value) -> Result<Value> {
        let handle = script_handle(services, args)?;
        if let Some(task) = self.active.remove(&handle) {
            drop(task);
            services.drain_query_drops();
        }
        Ok(json!({"status": "cancelled"}))
    }
}

fn script_handle(services: &mut NativeServices, args: &Value) -> Result<u64> {
    let Some(handle) = args["handle"].as_u64() else {
        services.allocate_handle();
        bail!("handle must be an integer");
    };
    Ok(handle)
}
