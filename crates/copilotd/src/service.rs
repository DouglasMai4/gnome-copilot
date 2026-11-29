use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cactus::FunctionCall;
use copilot_core::catalog::{self, ModelKind};
use copilot_core::config::Config;
use serde_json::{Value, json};
use tracing::{info, warn};
use zbus::fdo;
use zbus::object_server::SignalEmitter;

use crate::actions;
use crate::agent::{self, Agent, Item, Status};
use crate::hints;
use crate::models;
use crate::vision::{self, Detail, Frame};
use crate::voice::{self, Recorder};

const MAX_PENDING: usize = 32;

#[derive(Default)]
struct State {
    config: Config,

    downloads: HashMap<String, f64>,

    pending: HashMap<String, Vec<(u32, FunctionCall)>>,
    next_id: u64,

    recording: Option<Recorder>,
}

impl State {
    fn status(&self) -> &'static str {
        if !self.downloads.is_empty() {
            return "downloading";
        }
        let ready = self
            .config
            .active_model
            .as_deref()
            .and_then(catalog::find)
            .is_some_and(|m| models::is_installed(m) && models::engine_installed());
        if ready { "ready" } else { "no_model" }
    }

    fn save(&self) {
        if let Err(e) = self.config.save() {
            warn!("could not save config: {e:#}");
        }
    }
}

#[derive(Clone)]
pub struct Service {
    state: Arc<Mutex<State>>,
    agent: Arc<Mutex<Agent>>,
    http: reqwest::Client,
}

impl Service {
    pub fn new() -> Self {
        let mut config = Config::load();

        if let Some(id) = config.active_model.clone()
            && !catalog::find(&id).is_some_and(models::is_installed)
        {
            config.active_model = None;
        }
        Self {
            state: Arc::new(Mutex::new(State {
                config,
                ..State::default()
            })),
            agent: Arc::default(),
            http: models::client(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn notify(&self, emitter: &SignalEmitter<'_>) {
        let status = self.state().status();
        Self::models_changed(emitter).await.ok();
        Self::status_changed(emitter, status).await.ok();
    }

    async fn run_download(&self, emitter: SignalEmitter<'static>, id: String) {
        let model = catalog::find(&id).expect("checked by caller");
        let result = async {
            models::ensure_engine(&self.http).await?;
            let mut last = 0.0;
            let service = self.clone();
            let emitter2 = emitter.clone();
            let id2 = id.clone();
            models::download(
                &self.http,
                &model.artifact,
                &models::model_path(model),
                move |done, total| {
                    let fraction = if total > 0 {
                        done as f64 / total as f64
                    } else {
                        0.0
                    };

                    if fraction - last >= 0.01 || fraction >= 1.0 {
                        last = fraction;
                        service.state().downloads.insert(id2.clone(), fraction);
                        let (e, i) = (emitter2.clone(), id2.clone());
                        tokio::spawn(async move {
                            Service::download_progress(&e, &i, fraction).await.ok()
                        });
                    }
                },
            )
            .await
        }
        .await;

        {
            let mut st = self.state();
            st.downloads.remove(&id);
            if result.is_ok()
                && model.kind == ModelKind::Actions
                && st.config.active_model.is_none()
            {
                st.config.active_model = Some(id.clone());
                st.save();
            }
        }
        let error = result
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_default();
        match &result {
            Ok(()) => info!("downloaded {id}"),
            Err(_) => warn!("download of {id} failed: {error}"),
        }
        Self::download_finished(&emitter, &id, result.is_ok(), &error)
            .await
            .ok();
        self.notify(&emitter).await;
    }
}

impl Service {
    async fn see(
        &self,
        path: String,
        detail: Detail,
        regions: Vec<[f64; 4]>,
    ) -> fdo::Result<(Frame, Vec<vision::Element>)> {
        let model = vision_model()
            .filter(|_| models::engine_installed())
            .ok_or_else(|| {
                err("Baixe o Mirage nas configurações para o Copilot enxergar a tela.")
            })?;
        let (weights, engine) = (models::model_path(model), models::engine_path());
        let threads = self.state().config.threads;
        let agent = self.agent.clone();
        tokio::task::spawn_blocking(move || {
            let frame = Frame::load(std::path::Path::new(&path))?;
            let mut agent = agent.lock().unwrap_or_else(|e| e.into_inner());
            let regions: Vec<_> = regions
                .into_iter()
                .filter_map(|r| frame.region(r))
                .collect();
            let scenes = agent.describe(&engine, &weights, threads, &frame, detail, &regions)?;
            let elements = vision::elements(&scenes, frame.width, frame.height);
            Ok::<_, anyhow::Error>((frame, elements))
        })
        .await
        .map_err(|e| err(e.to_string()))?
        .map_err(|e| err(format!("Não consegui ler a tela: {e:#}")))
    }
}

fn speech_model() -> Option<&'static catalog::Model> {
    catalog::MODELS
        .iter()
        .find(|m| m.kind == ModelKind::Speech && m.supported && models::is_installed(m))
}

fn vision_model() -> Option<&'static catalog::Model> {
    catalog::MODELS
        .iter()
        .find(|m| m.kind == ModelKind::Vision && m.supported && models::is_installed(m))
}

fn reply(value: Value) -> String {
    value.to_string()
}

fn err(message: impl Into<String>) -> fdo::Error {
    fdo::Error::Failed(message.into())
}

#[zbus::interface(name = "io.github.GnomeCopilot1")]
impl Service {
    async fn get_status(&self) -> String {
        self.state().status().into()
    }

    async fn ask(&self, text: String) -> fdo::Result<String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err(err("pedido vazio"));
        }
        let cfg = self.state().config.clone();
        let model = cfg
            .active_model
            .as_deref()
            .and_then(catalog::find)
            .filter(|m| models::is_installed(m))
            .ok_or_else(|| err("Nenhum modelo instalado. Baixe o Needle nas configurações."))?;

        let tools = agent::enabled_tools(&cfg);
        let agent = self.agent.clone();
        let weights = models::model_path(model);
        let engine = models::engine_path();
        let steps = hints::steps(&text, cfg.max_steps as usize);
        let (model_id, threads) = (model.id.to_string(), cfg.threads);
        let started = std::time::Instant::now();
        let completions = tokio::task::spawn_blocking(move || {
            let mut agent = agent.lock().unwrap_or_else(|e| e.into_inner());
            steps
                .iter()
                .map(|step| {
                    let completion =
                        agent.propose(&engine, &model_id, &weights, threads, &tools, step)?;
                    Ok((step.clone(), completion))
                })
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .await
        .map_err(|e| err(e.to_string()))?
        .map_err(|e| err(format!("O modelo falhou: {e:#}")))?;

        let inference_ms = started.elapsed().as_millis() as u64;
        let completion = completions
            .last()
            .map(|(_, c)| c.clone())
            .unwrap_or_default();
        info!(confidence = ?completion.confidence, steps = completions.len(), inference_ms, "ask");

        let stats = |total_ms: u64| {
            json!({
                "model": model.name,
                "inference_ms": inference_ms,
                "total_ms": total_ms,
                "confidence": completion.confidence,
                "prefill_tps": completion.prefill_tps,
                "decode_tps": completion.decode_tps,
                "peak_ram_mb": completion.peak_ram_mb,
                "reasoning": completion.reasoning,
            })
        };
        let grounded: Vec<_> = completions
            .iter()
            .filter(|(_, c)| c.is_call())
            .map(|(step, c)| agent::ground(step, c))
            .filter(|calls| {
                calls
                    .iter()
                    .any(|(_, c)| c.is_none_or(|c| c >= agent::NOT_UNDERSTOOD))
            })
            .flatten()
            .collect();
        if grounded.is_empty() {
            let message = completions
                .first()
                .and_then(|(_, c)| c.response.clone())
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| {
                    "Tente algo como “abrir o Firefox” ou “ativar o estilo escuro”.".into()
                });
            let total = started.elapsed().as_millis() as u64;
            return Ok(reply(
                json!({"id": "", "items": [], "message": message, "stats": stats(total)}),
            ));
        }

        let mut items: Vec<Item> = Vec::new();
        let mut waiting = Vec::new();
        for (i, (call, confidence)) in grounded.iter().enumerate() {
            let mut item = agent::plan_item(i as u32, call, *confidence, &cfg);
            match item.status {
                Status::Done => agent::run_item(&mut item, call).await,
                Status::NeedsConfirmation | Status::Suggestion => {
                    waiting.push((i as u32, call.clone()))
                }
                Status::Shell | Status::Failed => {}
            }
            items.push(item);
        }

        let id = {
            let mut st = self.state();
            st.next_id += 1;
            let id = st.next_id.to_string();
            if !waiting.is_empty() {
                if st.pending.len() >= MAX_PENDING {
                    st.pending.clear();
                }
                st.pending.insert(id.clone(), waiting);
            }
            id
        };
        let total = started.elapsed().as_millis() as u64;
        Ok(reply(
            json!({"id": id, "items": items, "message": "", "stats": stats(total)}),
        ))
    }

    async fn confirm(&self, id: String, index: u32) -> fdo::Result<String> {
        let call = {
            let mut st = self.state();
            let list = st
                .pending
                .get_mut(&id)
                .ok_or_else(|| err("esse pedido expirou"))?;
            let pos = list
                .iter()
                .position(|(i, _)| *i == index)
                .ok_or_else(|| err("ação não encontrada"))?;
            let (_, call) = list.remove(pos);
            if list.is_empty() {
                st.pending.remove(&id);
            }
            call
        };
        let cfg = self.state().config.clone();
        let mut item = agent::plan_item(index, &call, None, &cfg);
        if item.status != Status::Failed {
            agent::run_item(&mut item, &call).await;
        }
        Ok(reply(json!(item)))
    }

    async fn dismiss(&self, id: String) {
        self.state().pending.remove(&id);
    }

    async fn shell_result(&self, action: String, ok: bool, message: String) {
        info!(%action, ok, %message, "shell action");
    }

    async fn start_listening(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if speech_model().is_none() || !models::engine_installed() {
            return Err(err("Baixe o Whistle nas configurações para usar a voz."));
        }
        {
            let mut st = self.state();
            if st.recording.is_some() {
                return Ok(());
            }
            let (level, mut levels) = tokio::sync::watch::channel(0.0);
            st.recording = Some(Recorder::start(level).map_err(|e| err(format!("{e:#}")))?);
            let emitter = emitter.to_owned();
            tokio::spawn(async move {
                while levels.changed().await.is_ok() {
                    let level = *levels.borrow_and_update();
                    Self::listening_level(&emitter, level as f64).await.ok();
                }
            });
        }
        Self::listening_changed(&emitter, true).await.ok();
        Ok(())
    }

    async fn cancel_listening(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        if self.state().recording.take().is_some() {
            Self::listening_changed(&emitter, false).await.ok();
        }
    }

    async fn stop_listening(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let recorder = self
            .state()
            .recording
            .take()
            .ok_or_else(|| err("o microfone não está aberto"))?;
        Self::listening_changed(&emitter, false).await.ok();
        let pcm = recorder.stop().await.map_err(|e| err(format!("{e:#}")))?;
        if !voice::has_speech(&pcm) {
            return Ok(reply(json!({"text": "", "language": null, "ms": 0})));
        }

        let model = speech_model().ok_or_else(|| err("o Whistle foi removido"))?;
        let (weights, engine) = (models::model_path(model), models::engine_path());
        let (threads, language) = {
            let st = self.state();
            (st.config.threads, st.config.speech_language.clone())
        };
        let agent = self.agent.clone();
        let started = std::time::Instant::now();
        let transcript = tokio::task::spawn_blocking(move || {
            let mut agent = agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.transcribe(&engine, &weights, threads, &pcm, &language)
        })
        .await
        .map_err(|e| err(e.to_string()))?
        .map_err(|e| err(format!("A transcrição falhou: {e:#}")))?;

        let ms = started.elapsed().as_millis() as u64;
        info!(ms, language = ?transcript.language, "transcribe");
        Ok(reply(
            json!({"text": transcript.text.trim(), "language": transcript.language, "ms": ms}),
        ))
    }

    async fn describe_screen(
        &self,
        path: String,
        detail: String,
        regions: Vec<(f64, f64, f64, f64)>,
    ) -> fdo::Result<String> {
        let detail = match detail.as_str() {
            "full" => Detail::Full,
            _ => Detail::Fast,
        };
        let started = std::time::Instant::now();
        let regions = regions
            .into_iter()
            .map(|(x, y, w, h)| [x, y, w, h])
            .collect();
        let (frame, elements) = self.see(path, detail, regions).await?;
        let ms = started.elapsed().as_millis() as u64;
        info!(ms, elements = elements.len(), ?detail, "describe");
        Ok(reply(json!({
            "width": frame.width,
            "height": frame.height,
            "elements": elements,
            "ms": ms,
        })))
    }

    async fn locate(&self, path: String, target: String) -> fdo::Result<String> {
        let target = target.trim().to_string();
        if target.is_empty() {
            return Err(err("diga o que devo procurar na tela"));
        }
        let started = std::time::Instant::now();
        let mut found = None;
        for detail in [Detail::Fast, Detail::Full] {
            let (_, elements) = self.see(path.clone(), detail, Vec::new()).await?;
            found = vision::find(&elements, &target).cloned();
            if found.is_some() {
                break;
            }
        }
        let ms = started.elapsed().as_millis() as u64;
        info!(ms, found = found.is_some(), "locate");
        Ok(reply(json!({"element": found, "ms": ms})))
    }

    async fn get_models(&self) -> String {
        let st = self.state();
        let list: Vec<Value> = catalog::MODELS
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "name": m.name,
                    "kind": m.kind,
                    "summary": m.summary,
                    "size": m.artifact.size,
                    "supported": m.supported,
                    "installed": models::is_installed(m),
                    "active": st.config.active_model.as_deref() == Some(m.id),
                    "progress": st.downloads.get(m.id).copied(),
                })
            })
            .collect();
        reply(json!(list))
    }

    async fn download(
        &self,
        id: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let model = catalog::find(&id).ok_or_else(|| err("modelo desconhecido"))?;
        if !model.supported {
            return Err(err("esse modelo chega numa próxima versão"));
        }
        {
            let mut st = self.state();
            if st.downloads.contains_key(&id) {
                return Ok(());
            }
            st.downloads.insert(id.clone(), 0.0);
        }
        self.notify(&emitter).await;
        let service = self.clone();
        let emitter = emitter.to_owned();
        tokio::spawn(async move { service.run_download(emitter, id).await });
        Ok(())
    }

    async fn remove_model(
        &self,
        id: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let model = catalog::find(&id).ok_or_else(|| err("modelo desconhecido"))?;
        {
            let mut st = self.state();
            if st.config.active_model.as_deref() == Some(model.id) {
                st.config.active_model = None;
                st.save();
            }
        }
        self.agent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unload();
        models::remove(model).map_err(|e| err(e.to_string()))?;
        self.notify(&emitter).await;
        Ok(())
    }

    async fn set_active_model(
        &self,
        id: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let model = catalog::find(&id).ok_or_else(|| err("modelo desconhecido"))?;
        if model.kind != ModelKind::Actions || !models::is_installed(model) {
            return Err(err("esse modelo não pode ser ativado"));
        }
        {
            let mut st = self.state();
            st.config.active_model = Some(model.id.into());
            st.save();
        }
        self.notify(&emitter).await;
        Ok(())
    }

    async fn get_actions(&self) -> String {
        let st = self.state();
        let list: Vec<Value> = actions::ACTIONS
            .iter()
            .map(|a| {
                json!({
                    "name": a.name,
                    "label": a.label,
                    "risk": a.risk,
                    "enabled": st.config.action_enabled(a.name),
                    "always_confirm": actions::always_confirm(a.name),
                })
            })
            .collect();
        reply(json!(list))
    }

    async fn set_action_enabled(&self, name: String, enabled: bool) -> fdo::Result<()> {
        actions::find(&name).ok_or_else(|| err("ação desconhecida"))?;
        let mut st = self.state();
        st.config.disabled_actions.retain(|n| n != &name);
        if !enabled {
            st.config.disabled_actions.push(name);
        }
        st.save();
        Ok(())
    }

    #[zbus(property)]
    async fn confirm_sensitive(&self) -> bool {
        self.state().config.confirm_sensitive
    }

    #[zbus(property)]
    async fn set_confirm_sensitive(&mut self, value: bool) {
        let mut st = self.state();
        st.config.confirm_sensitive = value;
        st.save();
    }

    #[zbus(property)]
    async fn speech_language(&self) -> String {
        self.state().config.speech_language.clone()
    }

    #[zbus(property)]
    async fn set_speech_language(&mut self, value: String) -> fdo::Result<()> {
        if !catalog::SPEECH_LANGUAGES
            .iter()
            .any(|(code, _)| *code == value)
        {
            return Err(err("idioma não suportado pelo Whistle"));
        }
        let mut st = self.state();
        st.config.speech_language = value;
        st.save();
        Ok(())
    }

    #[zbus(property)]
    async fn max_steps(&self) -> u32 {
        self.state().config.max_steps
    }

    #[zbus(property)]
    async fn set_max_steps(&mut self, value: u32) -> fdo::Result<()> {
        if !(1..=8).contains(&value) {
            return Err(err("use de 1 a 8 passos"));
        }
        let mut st = self.state();
        st.config.max_steps = value;
        st.save();
        Ok(())
    }

    #[zbus(signal)]
    async fn listening_changed(emitter: &SignalEmitter<'_>, listening: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn listening_level(emitter: &SignalEmitter<'_>, level: f64) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_changed(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn models_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn download_progress(
        emitter: &SignalEmitter<'_>,
        id: &str,
        fraction: f64,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn download_finished(
        emitter: &SignalEmitter<'_>,
        id: &str,
        ok: bool,
        error: &str,
    ) -> zbus::Result<()>;
}
