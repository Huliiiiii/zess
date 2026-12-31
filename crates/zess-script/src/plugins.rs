use std::collections::VecDeque;

use steel::{
    HashMap,
    gc::Gc,
    rvals::{Custom, Result as ScriptResult},
    steel_vm::register_fn::RegisterFn,
};

use super::*;
use registration::{
    active_registry, configuration_registry, name_string, registry_for, script_error,
};

#[derive(Clone)]
struct Identity(Plugin);

impl Custom for Identity {}

pub(crate) fn plugin_namespace(id: usize, value: &SteelVal) -> ScriptResult<String> {
    let Identity(plugin) = Identity::from_steelval(value)?;
    if !registry_for(id)?.borrow().plugins.owns_plugin(&plugin) {
        return Err(error("invalid plugin identity"));
    }
    Ok(plugin.namespace().to_owned())
}

fn error(message: impl Into<String>) -> SteelErr {
    SteelErr::new(ErrorKind::Generic, message.into())
}

fn global_name(value: SteelVal) -> ScriptResult<String> {
    let name = name_string(value)?;
    if name.contains('@') {
        return Err(error("qualified registration requires a plugin object"));
    }
    Ok(name)
}

fn member_name(
    registry: &ScriptRegistry,
    owner: &SteelVal,
    name: SteelVal,
) -> ScriptResult<String> {
    if matches!(owner, SteelVal::BoolV(false)) {
        return global_name(name);
    }
    let Identity(plugin) = Identity::from_steelval(owner)?;
    registry
        .plugins
        .member(&plugin, &name_string(name)?)
        .map_err(script_error)
}

pub(super) fn command_name(
    registry: &ScriptRegistry,
    owner: &SteelVal,
    name: SteelVal,
) -> ScriptResult<String> {
    registry.runtime.require_outside_transaction()?;
    let name = member_name(registry, owner, name)?;
    if !matches!(owner, SteelVal::BoolV(false)) && registry.plugins.lookup_command(&name).is_ok() {
        return Err(error(format!("duplicate plugin command: {name}")));
    }
    Ok(name)
}

#[derive(Default)]
struct PluginState {
    revision: u64,
    values: BTreeMap<String, SteelVal>,
    receipts: BTreeMap<String, Receipt>,
}

#[derive(Clone)]
struct TransactionId(Rc<()>);

impl Custom for TransactionId {}

struct Receipt {
    payload: SteelVal,
    result: SteelVal,
}

struct Batch {
    id: String,
    payload: SteelVal,
}

struct Transaction {
    id: TransactionId,
    namespace: String,
    batch: Option<Batch>,
    writes: BTreeMap<String, SteelVal>,
    publications: Vec<Publication>,
}

struct Publication {
    event: String,
    payload: SteelVal,
}

struct Delivery {
    subscriber: Handler,
    publication: Rc<Publication>,
}

#[derive(Default)]
pub(super) struct PluginRuntime {
    buffers: BTreeMap<String, String>,
    states: BTreeMap<String, PluginState>,
    revision: u64,
    transaction: Option<Transaction>,
    deliveries: VecDeque<Delivery>,
    errors: Vec<String>,
    dispatching: bool,
    read_only: bool,
}

impl PluginRuntime {
    pub(super) const fn in_subscriber(&self) -> bool {
        self.dispatching
    }

    pub(super) fn owns_buffer(&self, kind: &str) -> bool {
        self.buffers.contains_key(kind)
    }

    pub(super) fn require_outside_transaction(&self) -> ScriptResult<()> {
        if self.read_only {
            return Err(error(
                "operation unavailable in a read-only plugin callback",
            ));
        }
        if self.transaction.is_some() {
            return Err(error("operation unavailable inside a plugin transaction"));
        }
        Ok(())
    }

    fn transaction(&mut self, id: &TransactionId) -> ScriptResult<&mut Transaction> {
        self.transaction
            .as_mut()
            .filter(|tx| Rc::ptr_eq(&tx.id.0, &id.0))
            .ok_or_else(|| error("inactive plugin transaction"))
    }

    fn commit(&mut self, id: &TransactionId, result: &SteelVal) -> ScriptResult<Vec<Publication>> {
        let tx = self.transaction(id)?;
        let receipt = tx
            .batch
            .as_ref()
            .map(|batch| -> ScriptResult<_> {
                Ok((
                    batch.id.clone(),
                    Receipt {
                        payload: batch.payload.clone(),
                        result: copy_data(result)?,
                    },
                ))
            })
            .transpose()?;

        let tx = self.transaction.take().unwrap();
        let state = self.states.get_mut(&tx.namespace).unwrap();
        let mut changed = false;
        for (key, value) in tx.writes {
            if state.values.get(&key) != Some(&value) {
                state.values.insert(key, value);
                changed = true;
            }
        }
        if let Some((key, receipt)) = receipt {
            state.receipts.insert(key, receipt);
        }
        if changed {
            self.revision += 1;
            state.revision = self.revision;
        }
        Ok(tx.publications)
    }
}

impl ScriptRegistry {
    fn enqueue(&mut self, publications: impl IntoIterator<Item = Publication>) -> bool {
        let idle = !self.runtime.dispatching;
        for publication in publications {
            let publication = Rc::new(publication);
            self.runtime.deliveries.extend(
                self.plugins
                    .subscribers(&publication.event)
                    .iter()
                    .map(|subscriber| Delivery {
                        subscriber: subscriber.clone(),
                        publication: publication.clone(),
                    }),
            );
        }
        self.runtime.dispatching = !self.runtime.deliveries.is_empty() || self.runtime.dispatching;
        idle && self.runtime.dispatching
    }
}

impl ScriptRuntime {
    pub(crate) fn read_only<R>(&mut self, callback: impl FnOnce(&mut Self) -> R) -> R {
        let previous = self.registry.borrow().runtime.read_only;
        self.registry.borrow_mut().runtime.read_only = true;
        let result = callback(self);
        self.registry.borrow_mut().runtime.read_only = previous;
        result
    }

    pub fn buffer_plugin(&self, kind: &str) -> Option<String> {
        self.registry.borrow().runtime.buffers.get(kind).cloned()
    }

    pub fn plugin_revision(&self, namespace: &str) -> Option<u64> {
        self.registry
            .borrow()
            .runtime
            .states
            .get(namespace)
            .map(|state| state.revision)
    }

    pub fn state_revision(&self) -> u64 {
        self.registry.borrow().runtime.revision
    }

    pub fn take_event_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.registry.borrow_mut().runtime.errors)
    }

    pub(super) fn restore_plugin_data(&mut self, previous: &mut Self) {
        let previous_registry = previous.registry.borrow();
        let previous_runtime = &previous_registry.runtime;
        let mut registry = self.registry.borrow_mut();
        let ScriptRegistry {
            plugins, runtime, ..
        } = &mut *registry;
        let restore = |value: &SteelVal| {
            copy_data(value).expect("plugin transactions accept only portable values")
        };
        runtime.revision = previous_runtime.revision;
        for (namespace, state) in &mut runtime.states {
            if let Some(old) = previous_runtime.states.get(namespace) {
                state.revision = old.revision;
                state.values = old
                    .values
                    .iter()
                    .map(|(key, value)| (key.clone(), restore(value)))
                    .collect();
                state.receipts = old
                    .receipts
                    .iter()
                    .map(|(id, receipt)| {
                        (
                            id.clone(),
                            Receipt {
                                payload: restore(&receipt.payload),
                                result: restore(&receipt.result),
                            },
                        )
                    })
                    .collect();
            }
        }

        for (&buffer, state) in &previous.states {
            let kind = previous_registry
                .plugins
                .identities()
                .buffer_kind_name(state.kind)
                .to_string();
            let Some(namespace) = runtime.buffers.get(&kind) else {
                continue;
            };
            if previous_runtime.buffers.get(&kind) != Some(namespace) {
                continue;
            }
            let Some(kind) = plugins.identities().buffer_kind(&kind) else {
                continue;
            };
            let restore = |value: &steel::RootedSteelVal| {
                copy_data(value.value()).map(|value| value.as_rooted())
            };
            let views = state
                .views
                .iter()
                .map(|(&view, state)| {
                    let memories = state
                        .memories
                        .iter()
                        .filter_map(|(&mode, memory)| {
                            restore(memory).ok().map(|value| (mode, value))
                        })
                        .collect();
                    (
                        view,
                        ScriptView {
                            value: restore(&state.value)
                                .unwrap_or_else(|_| SteelVal::Void.as_rooted()),
                            memories,
                        },
                    )
                })
                .collect();
            self.states.insert(
                buffer,
                ScriptState {
                    kind,
                    value: restore(&state.value).unwrap_or_else(|_| SteelVal::Void.as_rooted()),
                    views,
                },
            );
        }
    }
}

fn copy_data(value: &SteelVal) -> ScriptResult<SteelVal> {
    Ok(match value {
        SteelVal::Void
        | SteelVal::IntV(_)
        | SteelVal::BoolV(_)
        | SteelVal::CharV(_)
        | SteelVal::NumV(_) => value.clone(),
        SteelVal::BigNum(number) => SteelVal::BigNum(Gc::new(number.as_ref().clone())),
        SteelVal::StringV(text) => SteelVal::StringV(text.to_string().into()),
        SteelVal::SymbolV(name) => SteelVal::SymbolV(name.to_string().into()),
        SteelVal::ListV(values) => {
            SteelVal::ListV(values.iter().map(copy_data).collect::<ScriptResult<_>>()?)
        }
        SteelVal::VectorV(values) => {
            SteelVal::VectorV(values.iter().map(copy_data).collect::<ScriptResult<_>>()?)
        }
        SteelVal::HashMapV(values) => {
            let entries = values
                .iter()
                .map(|(key, value)| Ok((copy_data(key)?, copy_data(value)?)))
                .collect::<ScriptResult<HashMap<_, _>>>()?;
            SteelVal::HashMapV(Gc::new(entries).into())
        }
        _ => return Err(error("expected immutable plugin data")),
    })
}

pub(super) fn register(engine: &mut Engine, id: usize) {
    engine.register_fn("%plugin?", |value: SteelVal| {
        Identity::from_steelval(&value).is_ok()
    });
    engine.register_fn(
        "%register-plugin",
        move |namespace: String| -> ScriptResult<Identity> {
            let registry = configuration_registry(id)?;
            let mut registry = registry.borrow_mut();
            let plugin = registry
                .plugins
                .register_plugin(&namespace)
                .map_err(script_error)?;
            registry
                .runtime
                .states
                .insert(namespace, PluginState::default());
            Ok(Identity(plugin))
        },
    );
    engine.register_fn(
        "%register-buffer",
        move |owner: SteelVal, kind: SteelVal, handler: SteelVal| -> ScriptResult<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            let kind = member_name(&registry, &owner, kind)?;
            let handler = Handler::new(handler)?;
            if let Ok(Identity(plugin)) = Identity::from_steelval(&owner) {
                if registry.plugins.buffer_backend(&kind).is_some() {
                    return Err(error(format!("duplicate plugin buffer: {kind}")));
                }
                registry
                    .runtime
                    .buffers
                    .insert(kind.clone(), plugin.namespace().to_owned());
            }
            registry
                .plugins
                .register_buffer(&kind, BufferBackend::External(handler));
            Ok(())
        },
    );
    engine.register_fn(
        "%register-api",
        move |owner: SteelVal, name: SteelVal, handler: SteelVal| -> ScriptResult<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.require_outside_transaction()?;
            let plugin = match owner {
                SteelVal::BoolV(false) => None,
                value => Some(Identity::from_steelval(&value)?.0),
            };
            registry
                .plugins
                .register_script_api(plugin.as_ref(), &name_string(name)?, Handler::new(handler)?)
                .map_err(script_error)
        },
    );
    engine.register_fn(
        "%api-handler",
        move |name: SteelVal| -> ScriptResult<SteelVal> {
            let registry = registry_for(id)?;
            let registry = registry.borrow();
            match registry
                .plugins
                .api(&name_string(name)?)
                .map_err(script_error)?
            {
                ApiHandler::Script(handler) => Ok(handler.function()),
                ApiHandler::Native(_) => Ok(SteelVal::BoolV(false)),
            }
        },
    );
    engine.register_fn(
        "%event-handler",
        move |name: SteelVal| -> ScriptResult<SteelVal> {
            let registry = registry_for(id)?;
            let registry = registry.borrow();
            let name = name_string(name)?;
            registry
                .plugins
                .events
                .get(&name)
                .map(Handler::function)
                .ok_or_else(|| error(format!("unknown event: {name}")))
        },
    );
    register_events(engine, id);
    register_state(engine, id);
}

fn register_events(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "subscribe-event",
        move |event: String, handler: SteelVal| -> ScriptResult<()> {
            configuration_registry(id)?
                .borrow_mut()
                .plugins
                .subscribe(event, Handler::new(handler)?)
                .map_err(script_error)
        },
    );
    engine.register_fn(
        "%publish",
        move |owner: Identity, member: SteelVal, payload: SteelVal| -> ScriptResult<bool> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            if registry.runtime.read_only {
                return Err(error(
                    "publication unavailable in a read-only plugin callback",
                ));
            }
            let event = registry
                .plugins
                .member(&owner.0, &name_string(member)?)
                .map_err(script_error)?;
            let publication = Publication {
                event,
                payload: copy_data(&payload)?,
            };
            if let Some(tx) = &mut registry.runtime.transaction {
                if tx.namespace != owner.0.namespace() {
                    return Err(error("cannot publish for another plugin in a transaction"));
                }
                tx.publications.push(publication);
                Ok(false)
            } else {
                Ok(registry.enqueue([publication]))
            }
        },
    );
    engine.register_fn("%next-delivery", move || -> ScriptResult<SteelVal> {
        let registry = registry_for(id)?;
        let mut registry = registry.borrow_mut();
        let Some(delivery) = registry.runtime.deliveries.pop_front() else {
            registry.runtime.dispatching = false;
            return Ok(SteelVal::BoolV(false));
        };
        vec![
            delivery.publication.event.clone().into_steelval()?,
            delivery.subscriber.function(),
            delivery.publication.payload.clone(),
        ]
        .into_steelval()
    });
    engine.register_fn(
        "%subscriber-failed",
        move |event: String, reason: String| -> ScriptResult<()> {
            registry_for(id)?
                .borrow_mut()
                .runtime
                .errors
                .push(format!("{event}: {reason}"));
            Ok(())
        },
    );
}

fn register_state(engine: &mut Engine, id: usize) {
    engine.register_fn(
        "plugin-state",
        move |plugin: SteelVal, key: SteelVal, fallback: SteelVal| -> ScriptResult<SteelVal> {
            let namespace = plugin_namespace(id, &plugin)?;
            let registry = registry_for(id)?;
            let registry = registry.borrow();
            let state = &registry.runtime.states[&namespace];
            Ok(state
                .values
                .get(&name_string(key)?)
                .cloned()
                .unwrap_or(fallback))
        },
    );
    engine.register_fn(
        "%begin-transaction",
        move |plugin: SteelVal, batch: Vec<SteelVal>| -> ScriptResult<SteelVal> {
            let namespace = plugin_namespace(id, &plugin)?;
            let registry = active_registry(id)?;
            let mut registry = registry.borrow_mut();
            let batch = match batch.as_slice() {
                [] => None,
                [SteelVal::StringV(batch_id), payload] if !batch_id.is_empty() => {
                    let batch_id = batch_id.as_str();
                    let payload = copy_data(payload)?;
                    let state = &registry.runtime.states[&namespace];
                    if let Some(receipt) = state.receipts.get(batch_id) {
                        if receipt.payload != payload {
                            return Err(error(format!("batch {batch_id:?} has different content")));
                        }
                        return vec![receipt.result.clone()].into_steelval();
                    }
                    Some(Batch {
                        id: batch_id.to_owned(),
                        payload,
                    })
                }
                _ => return Err(error("expected a nonempty batch ID and payload")),
            };
            let transaction = TransactionId(Rc::new(()));
            registry.runtime.transaction = Some(Transaction {
                id: transaction.clone(),
                namespace,
                batch,
                writes: BTreeMap::new(),
                publications: Vec::new(),
            });
            transaction.into_steelval()
        },
    );
    engine.register_fn(
        "transaction-get",
        move |tx: TransactionId, key: SteelVal, fallback: SteelVal| -> ScriptResult<SteelVal> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let runtime = &mut registry.runtime;
            let tx = runtime.transaction(&tx)?;
            let key = name_string(key)?;
            if let Some(value) = tx.writes.get(&key) {
                return Ok(value.clone());
            }
            let namespace = tx.namespace.clone();
            Ok(runtime.states[&namespace]
                .values
                .get(&key)
                .cloned()
                .unwrap_or(fallback))
        },
    );
    engine.register_fn(
        "transaction-set!",
        move |tx: TransactionId, key: SteelVal, value: SteelVal| -> ScriptResult<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let tx = registry.runtime.transaction(&tx)?;
            tx.writes.insert(name_string(key)?, copy_data(&value)?);
            Ok(())
        },
    );
    engine.register_fn(
        "%rollback-transaction",
        move |tx: TransactionId| -> ScriptResult<()> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            registry.runtime.transaction(&tx)?;
            registry.runtime.transaction = None;
            Ok(())
        },
    );
    engine.register_fn(
        "%commit-transaction",
        move |tx: TransactionId, result: SteelVal| -> ScriptResult<bool> {
            let registry = registry_for(id)?;
            let mut registry = registry.borrow_mut();
            let publications = registry.runtime.commit(&tx, &result)?;
            Ok(registry.enqueue(publications))
        },
    );
}
