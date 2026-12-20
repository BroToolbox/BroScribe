use std::fs::File;
use std::io::Cursor;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Mutex;

use broscribe_platform::dictation::native::{MuteControl, MuteJournal, MuteRecovery};
use broscribe_platform::{Error, MuteOutcome, Result, SystemAudioMuter};

use super::{Graph, NodeBinding, pw, roundtrip, spa};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct LinuxSystemAudioMuter;
static OPERATION: Mutex<()> = Mutex::new(());

fn private(file: &File) -> Result<()> {
    let metadata = file
        .metadata()
        .map_err(|e| Error::io("checking mute crash marker ownership", e))?;
    if metadata.mode() & 0o077 != 0 || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(Error::InvalidInput(
            "the dictation mute crash marker must be private and owned by you".into(),
        ));
    }
    Ok(())
}

struct SinkGraph {
    graph: Graph,
    _registry: pw::registry::RegistryRc,
    _error_listener: pw::core::Listener,
    error: Rc<RefCell<Option<String>>>,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    loop_: pw::main_loop::MainLoopRc,
}

impl SinkGraph {
    fn open() -> Result<Self> {
        pw::init();
        let loop_ = pw::main_loop::MainLoopRc::new(None).map_err(error)?;
        let context = pw::context::ContextRc::new(&loop_, None).map_err(error)?;
        let core = context.connect_rc(None).map_err(error)?;
        let failure = Rc::new(RefCell::new(None));
        let reported = failure.clone();
        let error_listener = core
            .add_listener_local()
            .error(move |_, _, _, message| *reported.borrow_mut() = Some(message.to_owned()))
            .register();
        let registry = core.get_registry_rc().map_err(error)?;
        let graph = Graph::new(&registry);
        let value = Self {
            loop_,
            _context: context,
            core,
            error: failure,
            _error_listener: error_listener,
            _registry: registry,
            graph,
        };
        value.sync()?;
        value.sync()?;
        Ok(value)
    }

    fn sync(&self) -> Result<()> {
        let result = roundtrip(self.loop_.loop_(), &self.core, &self.error);
        let reported = self.error.borrow_mut().take();
        result?;
        if let Some(error) = reported {
            return Err(crate::platform_error("reading PipeWire output", error));
        }
        Ok(())
    }

    fn with_sink<T>(
        &self,
        name: &str,
        f: impl FnOnce(&NodeBinding) -> Result<T>,
    ) -> Result<Option<T>> {
        let id = {
            let nodes = self.graph.nodes.borrow();
            let mut ids = nodes
                .iter()
                .filter(|(_, node)| {
                    node.properties
                        .get("media.class")
                        .is_some_and(|class| class == "Audio/Sink")
                        && node
                            .properties
                            .get("node.name")
                            .is_some_and(|value| value == name)
                })
                .map(|(&id, _)| id);
            let Some(id) = ids.next() else {
                return Ok(None);
            };
            if ids.next().is_some() {
                return Ok(None);
            }
            id
        };
        // PipeWire dispatch also updates Graph's binding map. A detached
        // clone lets roundtrips run without holding a RefCell borrow.
        let binding = self.graph._bindings.borrow().get(&id).cloned();
        let Some(binding) = binding.filter(|binding| binding.mute_writable.get()) else {
            return Ok(None);
        };
        f(&binding).map(Some)
    }

    fn mute(&self, node: &pw::node::Node) -> Result<Option<bool>> {
        let value = Rc::new(Cell::new(None));
        let received = value.clone();
        let _listener = node
            .add_listener_local()
            .param(move |_, id, _, _, parameter| {
                if id != spa::param::ParamType::Props {
                    return;
                }
                let Some(parameter) = parameter else { return };
                let Ok((_, spa::pod::Value::Object(object))) =
                    spa::pod::deserialize::PodDeserializer::deserialize_any_from(
                        parameter.as_bytes(),
                    )
                else {
                    return;
                };
                for property in object.properties {
                    if property.key == spa::sys::SPA_PROP_mute
                        && let spa::pod::Value::Bool(mute) = property.value
                    {
                        received.set(Some(mute));
                    }
                }
            })
            .register();
        node.enum_params(0, Some(spa::param::ParamType::Props), 0, u32::MAX);
        self.sync()?;
        Ok(value.get())
    }

    fn confirm(&self, node: &pw::node::Node, muted: bool) -> Result<()> {
        if self.mute(node)? == Some(muted) {
            Ok(())
        } else {
            Err(Error::Unsupported(
                "PipeWire did not confirm the change to the output mute control".into(),
            ))
        }
    }
}

fn error(e: impl std::fmt::Display) -> Error {
    crate::platform_error("accessing PipeWire output mute", e)
}

fn set(node: &pw::node::Node, mute: bool) -> Result<()> {
    let props = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: spa::param::ParamType::Props.as_raw(),
        properties: vec![spa::pod::Property::new(
            spa::sys::SPA_PROP_mute,
            spa::pod::Value::Bool(mute),
        )],
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &spa::pod::Value::Object(props),
    )
    .map_err(error)?
    .0
    .into_inner();
    let pod = spa::pod::Pod::from_bytes(&bytes)
        .ok_or_else(|| Error::Internal("invalid PipeWire mute property".into()))?;
    // set_param queues a request. Its result is established by a roundtrip
    // and observed state, with the marker retained in the uncertain interval.
    node.set_param(spa::param::ParamType::Props, 0, pod);
    Ok(())
}

impl LinuxSystemAudioMuter {
    fn recover_status(&self, path: &Path) -> Result<MuteRecovery> {
        let _guard = OPERATION.lock().unwrap_or_else(|e| e.into_inner());
        let journal = MuteJournal::read(path, private)?;
        if journal.is_empty() {
            return journal.recover_status(path, |_| Ok(false));
        }
        let Ok(graph) = SinkGraph::open() else {
            return Ok(MuteRecovery {
                recovered: false,
                pending: true,
            });
        };
        journal.recover_status(path, |entry| {
            graph.error.borrow_mut().take();
            if entry.control != MuteControl::Mute {
                return Ok(false);
            }
            graph
                .with_sink(&entry.device_uid, |binding| {
                    let node = &binding._node;
                    match graph.mute(node)? {
                        Some(true) => {
                            set(node, false)?;
                            graph.confirm(node, false)?;
                        }
                        Some(false) => {}
                        None => return Ok(false),
                    }
                    Ok(true)
                })
                .map(|handled| handled.unwrap_or(false))
        })
    }
}

impl SystemAudioMuter for LinuxSystemAudioMuter {
    fn mute_for_dictation(&self, path: &Path) -> Result<MuteOutcome> {
        let _guard = OPERATION.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(graph) = SinkGraph::open() else {
            return Ok(MuteOutcome::Unsupported);
        };
        let Some(name) = graph.graph.default_sink.borrow().name.clone() else {
            return Ok(MuteOutcome::Unsupported);
        };
        graph
            .with_sink(&name, |binding| {
                let node = &binding._node;
                let mut journal = MuteJournal::read(path, private)?;
                if journal.pending(&name) {
                    return Err(Error::AlreadyExists(
                        "dictation mute recovery is pending for this output".into(),
                    ));
                }
                match graph.mute(node) {
                    Ok(Some(true)) => return Ok(MuteOutcome::AlreadyMuted),
                    Ok(Some(false)) => {}
                    _ => return Ok(MuteOutcome::Unsupported),
                }
                journal.apply(path, name.clone(), MuteControl::Mute, || set(node, true))?;
                graph.confirm(node, true)?;
                Ok(MuteOutcome::Muted)
            })
            .map(|outcome| outcome.unwrap_or(MuteOutcome::Unsupported))
    }

    fn restore(&self, path: &Path) -> Result<()> {
        if self.recover_status(path)?.pending {
            return Err(Error::Service {
                code: "dictation_mute_recovery_pending",
                message: "System audio unmute is still pending until the muted output reconnects."
                    .into(),
            });
        }
        Ok(())
    }

    fn recover_from_crash_marker(&self, path: &Path) -> Result<bool> {
        self.recover_status(path).map(|outcome| outcome.recovered)
    }
}
