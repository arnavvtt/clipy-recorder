//! What the person chose for Do: on or off, how far it may go, whose model
//! decides the next step, and what they agreed to.
//!
//! Do is off until it is turned on, except in the beta, where it is ready to
//! try ([`ready_by_default`]). In both, a run needs an agreement for exactly
//! where its data goes ([`Destination::agreement`]): choosing another model,
//! or turning pictures on, asks again before anything is sent there.

use clipy_local_act::{Mode, PlannerConfig};
use clipy_local_edition::settings::{moment_provider, KeyFile, ModelPreset, MomentProvider, StoredModel};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_KEY: &str = "act";

/// Who decides the next step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Brain {
    /// The `claude` command line tool, signed in to the person's plan.
    #[default]
    Claude,
    /// The `codex` command line tool, signed in to the person's plan.
    Codex,
    /// The model provider and key from the Local settings.
    Provider,
    /// A model on this computer (Ollama or LM Studio).
    Local,
}

/// Which app runs the model on this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LocalApp {
    #[default]
    Ollama,
    LmStudio,
}

impl LocalApp {
    fn preset(self) -> ModelPreset {
        match self {
            LocalApp::Ollama => ModelPreset::Ollama,
            LocalApp::LmStudio => ModelPreset::LmStudio,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Stored {
    pub enabled: bool,
    pub mode: Mode,
    /// Drive is offered only with this switch on.
    pub drive_allowed: bool,
    pub brain: Brain,
    /// Send pictures of the window too, not only its text. For a provider or
    /// a model on this computer; the two plans always get them.
    pub pictures: bool,
    /// Do not record runs. Off by default: a run is recorded.
    pub skip_recording: bool,
    pub local_app: LocalApp,
    pub local_model: String,
    /// The destinations agreed to ([`Destination::agreement`]).
    pub agreed: Vec<String>,
}

impl Stored {
    /// The mode a run uses. Drive needs its own switch; without it a stored
    /// Drive is Background.
    pub(crate) fn effective_mode(&self) -> Mode {
        if self.mode == Mode::Drive && !self.drive_allowed {
            Mode::Background
        } else {
            self.mode
        }
    }
}

/// Where a run's data goes, for the disclosure and the agreement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Destination {
    pub kind: DestinationKind,
    /// The company or model app, for example "Anthropic".
    pub name: String,
    /// The host the text is sent to. Empty for the command line tools, which
    /// choose it themselves.
    pub host: String,
    pub pictures: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DestinationKind {
    ClaudePlan,
    CodexPlan,
    Provider,
    ThisComputer,
}

impl Destination {
    /// What an agreement covers. A different host, or pictures as well as
    /// text, is a different agreement.
    pub(crate) fn agreement(&self) -> String {
        let to = match self.kind {
            DestinationKind::ClaudePlan => "claude-plan".to_string(),
            DestinationKind::CodexPlan => "codex-plan".to_string(),
            DestinationKind::Provider => format!("host:{}", self.host.to_ascii_lowercase()),
            DestinationKind::ThisComputer => "this-computer".to_string(),
        };
        if self.pictures {
            format!("{to}+pictures")
        } else {
            to
        }
    }

    /// The sentence kept with a run's recording: where its data went.
    pub(crate) fn statement(&self) -> String {
        let what = if self.pictures {
            "the task, the names, web addresses and text of the windows it worked in, and pictures of them,"
        } else {
            "the task and the names, web addresses and text of the windows it worked in"
        };
        match self.kind {
            DestinationKind::ClaudePlan => {
                format!("To choose each step, {what} were sent to Anthropic through the Claude command line tool, on the user's own plan.")
            }
            DestinationKind::CodexPlan => {
                format!("To choose each step, {what} were sent to OpenAI through the Codex command line tool, on the user's own plan.")
            }
            DestinationKind::Provider => format!(
                "To choose each step, {what} were sent to {} ({}) with the user's own key.",
                self.name, self.host
            ),
            DestinationKind::ThisComputer => format!(
                "To choose each step, {what} were read by {}, a model app on this computer.",
                self.name
            ),
        }
    }
}

/// The planner a run uses and where its data goes, or why there is none.
pub(crate) fn planner(
    stored: &Stored,
    provider_settings: &clipy_local_edition::settings::StoredSettings,
    keys: &KeyFile,
) -> Result<(PlannerConfig, Destination), String> {
    let plan = |kind, name: &str| Destination {
        kind,
        name: name.into(),
        host: String::new(),
        // The engine sends these tools a picture of the window as well.
        pictures: true,
    };
    match stored.brain {
        Brain::Claude => Ok((
            PlannerConfig::ClaudeCli { path: None, model: None },
            plan(DestinationKind::ClaudePlan, "Anthropic"),
        )),
        Brain::Codex => Ok((
            PlannerConfig::CodexCli { path: None, model: None },
            plan(DestinationKind::CodexPlan, "OpenAI"),
        )),
        Brain::Provider => match moment_provider(provider_settings, keys) {
            MomentProvider::RulesOnly => Err(crate::i18n::t("errors.doNoProvider")),
            other => provider(other, stored.pictures),
        },
        Brain::Local => {
            let model = stored.local_model.trim();
            if model.is_empty() {
                return Err(crate::i18n::t("errors.doNoLocalModel"));
            }
            // Ollama runs these on its own servers, not on this computer.
            if runs_in_the_cloud(model) {
                return Err(crate::i18n::t("errors.doCloudModel"));
            }
            let mut settings = provider_settings.clone();
            settings.model = StoredModel {
                preset: stored.local_app.preset(),
                model: Some(model.to_string()),
                base_url: None,
            };
            provider(moment_provider(&settings, &KeyFile::default()), stored.pictures)
        }
    }
}

fn provider(found: MomentProvider, pictures: bool) -> Result<(PlannerConfig, Destination), String> {
    match found {
        MomentProvider::Ready { config, recipient } => {
            let local = recipient.is_this_computer();
            // A model app on this computer can still pass a "cloud" model on.
            if local && runs_in_the_cloud(&config.model) {
                return Err(crate::i18n::t("errors.doCloudModel"));
            }
            Ok((
                PlannerConfig::OpenAi { provider: config, vision: pictures },
                Destination {
                    kind: if local { DestinationKind::ThisComputer } else { DestinationKind::Provider },
                    name: recipient.name,
                    host: recipient.host,
                    pictures,
                },
            ))
        }
        MomentProvider::Unusable { message } => Err(message),
        MomentProvider::RulesOnly => Err(crate::i18n::t("errors.doNoProvider")),
    }
}

/// Ollama names the models it runs on its own servers `…-cloud` or `…:cloud`.
fn runs_in_the_cloud(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.ends_with("-cloud") || model.ends_with(":cloud")
}

/// The beta has Do on, with a key and its helper app, until the person says
/// otherwise. What a task sends still needs their agreement.
pub(crate) fn ready_by_default<R: Runtime>(app: &AppHandle<R>) -> bool {
    is_beta(&app.config().identifier)
}

fn is_beta(identifier: &str) -> bool {
    identifier.ends_with(".beta")
}

fn before_any_choice(beta: bool) -> Stored {
    Stored {
        enabled: beta,
        ..Stored::default()
    }
}

pub(crate) fn load<R: Runtime>(app: &AppHandle<R>) -> Stored {
    app.store(crate::commands::SETTINGS_STORE)
        .ok()
        .and_then(|store| store.get(STORE_KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_else(|| before_any_choice(ready_by_default(app)))
}

pub(crate) fn save(app: &AppHandle, stored: &Stored) -> Result<(), String> {
    let store = app
        .store(crate::commands::SETTINGS_STORE)
        .map_err(|e| format!("open settings: {e}"))?;
    store.set(
        STORE_KEY,
        serde_json::to_value(stored).map_err(|e| format!("save settings: {e}"))?,
    );
    store.save().map_err(|e| format!("save settings: {e}"))
}

/// Do is turned on, on a computer that can run it.
pub(crate) fn enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    super::supported() && load(app).enabled
}

/// The planner for the stored choice, with where its data goes.
pub(crate) fn chosen_planner(app: &AppHandle, stored: &Stored) -> Result<(PlannerConfig, Destination), String> {
    planner(
        stored,
        &crate::local::settings::load_settings(app),
        &crate::local::settings::load_keys(app),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipy_local_edition::settings::StoredSettings;

    fn with_provider(preset: ModelPreset, url: Option<&str>) -> StoredSettings {
        StoredSettings {
            model: StoredModel {
                preset,
                model: Some("some-model".into()),
                base_url: url.map(str::to_string),
            },
            ..provider_free()
        }
    }

    fn provider_free() -> StoredSettings {
        clipy_local_edition::settings::StoredSettings::defaults(crate::local::settings::PLATFORM)
    }

    #[test]
    fn nothing_is_on_by_default() {
        let stored = Stored::default();
        assert!(!stored.enabled && !stored.drive_allowed && !stored.pictures);
        assert!(stored.agreed.is_empty());
        assert_eq!(stored.effective_mode(), Mode::Background);
    }

    #[test]
    fn the_beta_starts_with_do_on_and_nothing_agreed_to() {
        assert!(is_beta("online.clipy.desktop.beta"));
        assert!(!is_beta("online.clipy.desktop"));
        assert_eq!(before_any_choice(false), Stored::default());
        let beta = before_any_choice(true);
        assert!(beta.enabled && beta.agreed.is_empty() && !beta.drive_allowed);
        assert_eq!(beta.effective_mode(), Mode::Background);
    }

    #[test]
    fn drive_needs_its_own_switch() {
        let mut stored = Stored { mode: Mode::Drive, ..Stored::default() };
        assert_eq!(stored.effective_mode(), Mode::Background);
        stored.drive_allowed = true;
        assert_eq!(stored.effective_mode(), Mode::Drive);
    }

    #[test]
    fn every_destination_needs_its_own_agreement() {
        let keys = KeyFile::default();
        let agreement = |stored: &Stored, settings: &StoredSettings| {
            planner(stored, settings, &keys).map(|(_, to)| to.agreement())
        };
        let claude = Stored::default();
        let codex = Stored { brain: Brain::Codex, ..Stored::default() };
        assert_eq!(agreement(&claude, &provider_free()).unwrap(), "claude-plan+pictures");
        assert_eq!(agreement(&codex, &provider_free()).unwrap(), "codex-plan+pictures");

        let own = Stored { brain: Brain::Provider, ..Stored::default() };
        let one = with_provider(ModelPreset::Custom, Some("https://Models.example.com/v1"));
        let two = with_provider(ModelPreset::Custom, Some("https://other.example.com/v1"));
        assert_eq!(agreement(&own, &one).unwrap(), "host:models.example.com");
        assert_ne!(agreement(&own, &one), agreement(&own, &two));
        let pictures = Stored { pictures: true, ..own.clone() };
        assert_eq!(agreement(&pictures, &one).unwrap(), "host:models.example.com+pictures");
        assert!(agreement(&own, &provider_free()).is_err(), "no provider chosen");
    }

    #[test]
    fn a_model_here_is_only_called_that_when_it_is() {
        let keys = KeyFile::default();
        let local = |model: &str| Stored {
            brain: Brain::Local,
            local_model: model.into(),
            ..Stored::default()
        };
        let (_, to) = planner(&local("qwen3:8b"), &provider_free(), &keys).unwrap();
        assert_eq!(to.kind, DestinationKind::ThisComputer);
        assert!(to.statement().contains("on this computer"));
        assert!(planner(&local(""), &provider_free(), &keys).is_err());
        // Ollama sends these to its own servers.
        assert!(planner(&local("gpt-oss:120b-cloud"), &provider_free(), &keys).is_err());
        assert!(planner(&local("glm-5:cloud"), &provider_free(), &keys).is_err());

        // A custom address on another computer is not "this computer", even
        // for a preset that usually is.
        let own = Stored { brain: Brain::Provider, ..Stored::default() };
        let away = with_provider(ModelPreset::Ollama, Some("http://192.168.1.9:11434/v1"));
        let (_, to) = planner(&own, &away, &keys).unwrap();
        assert_eq!(to.kind, DestinationKind::Provider);
        assert!(to.statement().contains("192.168.1.9"));
        let here = with_provider(ModelPreset::Ollama, None);
        assert_eq!(planner(&own, &here, &keys).unwrap().1.kind, DestinationKind::ThisComputer);
    }

    #[test]
    fn settings_from_another_version_still_load() {
        let stored: Stored = serde_json::from_str(r#"{"enabled":true,"mode":"guide"}"#).unwrap();
        assert!(stored.enabled);
        assert_eq!(stored.mode, Mode::Guide);
        assert_eq!(stored.brain, Brain::Claude);
    }
}
