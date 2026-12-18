//! The model and the reasoning effort of an ACP session.
//!
//! An agent says what it can run on when the session opens. ACP 1's session
//! config options are the current way: `session/new` returns
//! `configOptions`, a list of `{ id, name, category?, type, currentValue,
//! options }`, where a `select` option's `options` is a flat list of
//! `{ value, name }` or a list of groups `{ group, name, options }`. A value
//! is set with `session/set_config_option` (`{ sessionId, configId, value
//! }`), which answers the whole list again: setting the model may change
//! the efforts on offer, so the effort is chosen from the list the model's
//! answer returned. An agent may also push the list in a `session/update`
//! (`config_option_update`). Older agents (Gemini CLI) return `models`
//! instead (`{ availableModels: [{ modelId, name }], currentModelId }`),
//! take `session/set_model` (`{ sessionId, modelId }`) and have no effort.
//!
//! The model option is the one in category `model`, else the one with id
//! `model`; the effort option the one in category `thought_level`, else the
//! one with id `effort`, `thought_level` or `reasoning_effort`. A requested
//! value matches an offered `value` exactly, else ignoring case, else an
//! offered `name` ignoring case.
//!
//! A stage's [`Selection`] is applied once, after `session/new` and before
//! the first prompt ([`Client::select`]): the model, then the effort. A
//! value the agent cannot take (it offers no such option, does not offer
//! the value, or refuses the request) fails the selection when the node
//! asked for it itself ([`Requested::explicit`]); a value that came from a
//! stylesheet, the graph or the agent's own defaults is a warning
//! ([`MODEL_WARNING_EVENT`] and a stderr line) and the session continues on
//! what the agent has. Every selection ends with [`MODEL_EVENT`]: the model
//! and effort in effect.

use std::fmt;

use ir::{LogStream, StepEvent, Value};
use serde_json::json;

use super::{AcpError, BACKEND, Client, Turn};

/// The `kind` of the `StepEvent::Custom` payload an ACP stage records once
/// its session has its model: `{ kind, node, firing, attempt, backend,
/// model, reasoning_effort, requested: { model, reasoning_effort } }`.
/// `model` and `reasoning_effort` are what the agent reports in effect
/// after selection, `null` when it reports none; `requested` is what the
/// stage asked for, each `null` when it asked for nothing.
pub const MODEL_EVENT: &str = "attractor.acp.model";

/// The `kind` of the `StepEvent::Custom` payload an ACP stage records when
/// a model or effort it did not name itself could not be applied: `{ kind,
/// node, firing, attempt, backend, setting, requested, offered: [{ value,
/// name }], current, message }`. `setting` is `model` or
/// `reasoning_effort`; `current` is the value the session continues on.
pub const MODEL_WARNING_EVENT: &str = "attractor.acp.model.warning";

/// The failure class of a stage whose own `model` or `reasoning_effort` the
/// agent could not take.
pub const UNAVAILABLE_CLASS: &str = "acp_model_unavailable";

/// One value a stage asks its agent for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requested {
    pub value:    String,
    /// The node named the value itself: it must apply, or the stage fails.
    pub explicit: bool,
}

/// What a stage asks its agent to run on. Nothing asked leaves the agent on
/// its own model and effort.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub model:            Option<Requested>,
    pub reasoning_effort: Option<Requested>,
}

impl Selection {
    /// A stage's selection from its config: each value with whether the
    /// node named it itself. A blank value asks for nothing.
    #[must_use]
    pub fn new(
        model: Option<&str>,
        model_explicit: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_explicit: bool,
    ) -> Self {
        let requested = |value: Option<&str>, explicit| {
            let value = value.map(str::trim).filter(|value| !value.is_empty())?;
            Some(Requested {
                value: value.to_owned(),
                explicit,
            })
        };
        Self {
            model:            requested(model, model_explicit),
            reasoning_effort: requested(reasoning_effort, reasoning_effort_explicit),
        }
    }

    /// The defaults an `acp` value carries beside its agent (`model`,
    /// `reasoning_effort`): a hook's selection, never explicit.
    #[must_use]
    pub fn from_acp(acp: Option<&Value>) -> Self {
        let text = |key: &str| acp.and_then(|acp| acp.get(key)).and_then(Value::as_str);
        Self::new(text("model"), false, text("reasoning_effort"), false)
    }

    fn of(&self, setting: Setting) -> Option<&Requested> {
        match setting {
            Setting::Model => self.model.as_ref(),
            Setting::ReasoningEffort => self.reasoning_effort.as_ref(),
        }
    }
}

/// The two things a stage selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Model,
    ReasoningEffort,
}

impl Setting {
    /// The attribute's name, in events.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ReasoningEffort => "reasoning_effort",
        }
    }

    const fn noun(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ReasoningEffort => "reasoning effort",
        }
    }
}

/// The model and effort a session runs on, as the agent reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effective {
    pub model:            Option<String>,
    pub reasoning_effort: Option<String>,
}

/// One value an agent offers for an option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub name:  String,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name.is_empty() || self.name.eq_ignore_ascii_case(&self.value) {
            write!(f, "`{}`", self.value)
        } else {
            write!(f, "`{}` ({})", self.value, self.name)
        }
    }
}

/// Why a requested value did not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reason {
    /// The agent has no option for the setting.
    NoOption,
    /// The option does not offer the value.
    NotOffered,
    /// The agent answered the set request with an error.
    Refused(String),
    /// The agent answered the set request and stayed on another value.
    Kept(Option<String>),
}

/// A requested value the agent could not take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unavailable {
    pub setting:   Setting,
    pub requested: String,
    /// What the agent offers for the setting; empty when it offers no such
    /// option.
    pub offered:   Vec<Choice>,
    reason:        Reason,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let noun = self.setting.noun();
        let requested = &self.requested;
        match &self.reason {
            Reason::NoOption => {
                return write!(
                    f,
                    "{noun} `{requested}` cannot be selected: the ACP agent offers no {noun} \
                     selection"
                );
            }
            Reason::NotOffered => {
                write!(f, "the ACP agent does not offer {noun} `{requested}`")?;
            }
            Reason::Refused(message) => {
                write!(f, "the ACP agent refused {noun} `{requested}`: {message}")?;
            }
            Reason::Kept(current) => {
                write!(f, "the ACP agent did not switch to {noun} `{requested}`")?;
                if let Some(current) = current {
                    write!(f, " (it stays on `{current}`)")?;
                }
            }
        }
        let offered = self
            .offered
            .iter()
            .map(Choice::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        write!(f, "; it offers: {offered}")
    }
}

/// Why a selection did not complete.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SelectError {
    /// A value the node named itself could not be applied.
    #[error("{0}")]
    Unavailable(Unavailable),
    #[error(transparent)]
    Acp(#[from] AcpError),
}

/// One `select` config option of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigOption {
    id:       String,
    category: Option<String>,
    current:  Option<String>,
    choices:  Vec<Choice>,
}

/// What a session offers to select from: its config options, and the legacy
/// model list of an agent that has none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SessionOptions {
    config: Vec<ConfigOption>,
    legacy: Option<ConfigOption>,
}

impl SessionOptions {
    /// What a `session/new` result offers.
    pub(super) fn from_session_new(result: &Value) -> Self {
        Self {
            config: result
                .get("configOptions")
                .map(config_options)
                .unwrap_or_default(),
            legacy: result.get("models").and_then(legacy_models),
        }
    }

    /// Replace the config options with a list the agent sent: a
    /// `session/set_config_option` answer, or a `config_option_update`.
    pub(super) fn replace_config(&mut self, list: &Value) {
        self.config = config_options(list);
    }

    /// The config option of `setting`: by category, else by id.
    fn option(&self, setting: Setting) -> Option<&ConfigOption> {
        let (category, ids): (&str, &[&str]) = match setting {
            Setting::Model => ("model", &["model"]),
            Setting::ReasoningEffort => ("thought_level", &[
                "effort",
                "thought_level",
                "reasoning_effort",
            ]),
        };
        self.config
            .iter()
            .find(|option| option.category.as_deref() == Some(category))
            .or_else(|| {
                self.config
                    .iter()
                    .find(|option| ids.contains(&option.id.as_str()))
            })
    }

    fn effective(&self) -> Effective {
        let current = |setting| self.option(setting).and_then(|o| o.current.clone());
        Effective {
            model:            current(Setting::Model)
                .or_else(|| self.legacy.as_ref().and_then(|l| l.current.clone())),
            reasoning_effort: current(Setting::ReasoningEffort),
        }
    }
}

impl ConfigOption {
    /// The offered choice `requested` names: by value, else by value
    /// ignoring case, else by name ignoring case.
    fn choice(&self, requested: &str) -> Option<&Choice> {
        let by = |matches: &dyn Fn(&Choice) -> bool| self.choices.iter().find(|c| matches(c));
        by(&|choice| choice.value == requested)
            .or_else(|| by(&|choice| choice.value.eq_ignore_ascii_case(requested)))
            .or_else(|| by(&|choice| choice.name.eq_ignore_ascii_case(requested)))
    }
}

/// The `select` options of a `configOptions` list. Anything else (a
/// boolean option, an entry with no id) is not something a stage selects.
fn config_options(list: &Value) -> Vec<ConfigOption> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    list.as_array()
        .into_iter()
        .flatten()
        .filter(|option| option.get("type").and_then(Value::as_str) == Some("select"))
        .filter_map(|option| {
            Some(ConfigOption {
                id:       text(option, "id")?,
                category: text(option, "category"),
                current:  text(option, "currentValue"),
                choices:  option.get("options").map(choices).unwrap_or_default(),
            })
        })
        .collect()
}

/// A `select` option's choices: a flat list of `{ value, name }`, or groups
/// of them (`{ group, name, options }`), flattened in order.
fn choices(options: &Value) -> Vec<Choice> {
    let mut out = Vec::new();
    for entry in options.as_array().into_iter().flatten() {
        if let Some(grouped) = entry.get("options") {
            out.extend(choices(grouped));
        } else if let Some(value) = entry.get("value").and_then(Value::as_str) {
            out.push(Choice {
                value: value.to_owned(),
                name:  entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(value)
                    .to_owned(),
            });
        }
    }
    out
}

/// The legacy `models` of a `session/new` result, as one option.
fn legacy_models(models: &Value) -> Option<ConfigOption> {
    let available = models.get("availableModels")?.as_array()?;
    Some(ConfigOption {
        id:       "model".to_owned(),
        category: None,
        current:  models
            .get("currentModelId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        choices:  available
            .iter()
            .filter_map(|model| {
                let id = model.get("modelId").and_then(Value::as_str)?;
                Some(Choice {
                    value: id.to_owned(),
                    name:  model
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(id)
                        .to_owned(),
                })
            })
            .collect(),
    })
}

impl Client {
    /// The model and effort the session runs on now, as the agent reports
    /// them.
    #[must_use]
    pub fn effective(&self) -> Effective {
        self.options.effective()
    }

    /// Apply the stage's selection to the open session: the model, then the
    /// effort from the options the model's answer returned. A value the
    /// agent cannot take fails the selection when it is explicit; otherwise
    /// it is warned about and the session continues on the agent's own.
    /// Records [`MODEL_EVENT`] with what is in effect and returns it.
    pub async fn select(&mut self, selection: &Selection) -> Result<Effective, SelectError> {
        for setting in [Setting::Model, Setting::ReasoningEffort] {
            let Some(requested) = selection.of(setting) else {
                continue;
            };
            match self.apply(setting, &requested.value).await? {
                Ok(()) => {}
                Err(unavailable) if requested.explicit => {
                    return Err(SelectError::Unavailable(unavailable));
                }
                Err(unavailable) => self.warn_unavailable(&unavailable).await,
            }
        }
        let effective = self.effective();
        let _ = self
            .logs
            .send(StepEvent::Custom(json!({
                "kind": MODEL_EVENT,
                "node": self.stage.node,
                "firing": self.stage.firing,
                "attempt": self.stage.attempt,
                "backend": BACKEND,
                "model": effective.model,
                "reasoning_effort": effective.reasoning_effort,
                "requested": {
                    "model": selection.model.as_ref().map(|r| &r.value),
                    "reasoning_effort": selection.reasoning_effort.as_ref().map(|r| &r.value),
                },
            })))
            .await;
        Ok(effective)
    }

    /// Set one value. The outer error is the protocol failing; the inner
    /// one is the agent not taking the value.
    async fn apply(
        &mut self,
        setting: Setting,
        requested: &str,
    ) -> Result<Result<(), Unavailable>, AcpError> {
        // The config option, else (for the model) the legacy list.
        let (option, legacy) = match self.options.option(setting) {
            Some(option) => (option.clone(), false),
            None => match (&self.options.legacy, setting) {
                (Some(models), Setting::Model) => (models.clone(), true),
                _ => {
                    return Ok(Err(Unavailable {
                        setting,
                        requested: requested.to_owned(),
                        offered: Vec::new(),
                        reason: Reason::NoOption,
                    }));
                }
            },
        };
        let unavailable = |reason| Unavailable {
            setting,
            requested: requested.to_owned(),
            offered: option.choices.clone(),
            reason,
        };
        let Some(choice) = option.choice(requested) else {
            return Ok(Err(unavailable(Reason::NotOffered)));
        };
        if option.current.as_deref() == Some(choice.value.as_str()) {
            return Ok(Ok(()));
        }
        let session = self
            .session_id
            .clone()
            .ok_or_else(|| AcpError::Protocol("no session".into()))?;
        let (method, params) = if legacy {
            (
                "session/set_model",
                json!({ "sessionId": session, "modelId": choice.value }),
            )
        } else {
            (
                "session/set_config_option",
                json!({ "sessionId": session, "configId": option.id, "value": choice.value }),
            )
        };
        let mut scratch = Turn::default();
        let id = self.request(method, params.clone()).await?;
        let answer = self.response(id, method, &mut scratch).await;
        let mut event = serde_json::Map::new();
        event.insert("method".into(), json!(method));
        event.insert("params".into(), params);
        let result = match answer {
            Ok(result) => result,
            Err(AcpError::Rejected { message, .. }) => {
                event.insert("error".into(), json!(message));
                self.record(None, event).await;
                return Ok(Err(unavailable(Reason::Refused(message))));
            }
            Err(other) => return Err(other),
        };
        // The answer carries the whole list again; an agent that answers
        // without one took the value as asked.
        if legacy {
            if let Some(models) = &mut self.options.legacy {
                models.current = Some(choice.value.clone());
            }
        } else if let Some(list) = result.get("configOptions") {
            self.options.replace_config(list);
        } else if let Some(stored) = self
            .options
            .config
            .iter_mut()
            .find(|stored| stored.id == option.id)
        {
            stored.current = Some(choice.value.clone());
        }
        let current = if legacy {
            self.options.legacy.as_ref().and_then(|l| l.current.clone())
        } else {
            self.options
                .option(setting)
                .and_then(|option| option.current.clone())
        };
        event.insert("current".into(), json!(current));
        self.record(None, event).await;
        if current.as_deref() == Some(choice.value.as_str()) {
            Ok(Ok(()))
        } else {
            Ok(Err(unavailable(Reason::Kept(current))))
        }
    }

    /// Say that a value the stage did not name itself was not applied: the
    /// warning event and a stderr line.
    async fn warn_unavailable(&mut self, unavailable: &Unavailable) {
        let effective = self.effective();
        let current = match unavailable.setting {
            Setting::Model => effective.model,
            Setting::ReasoningEffort => effective.reasoning_effort,
        };
        let noun = unavailable.setting.noun();
        let message = match &current {
            Some(current) => format!("{unavailable}; continuing on {noun} `{current}`"),
            None => format!("{unavailable}; continuing on the agent's own {noun}"),
        };
        tracing::warn!(
            node = %self.stage.node,
            setting = unavailable.setting.name(),
            requested = %unavailable.requested,
            "an ACP agent default could not be applied"
        );
        let offered: Vec<Value> = unavailable
            .offered
            .iter()
            .map(|choice| json!({ "value": choice.value, "name": choice.name }))
            .collect();
        let _ = self
            .logs
            .send(StepEvent::Custom(json!({
                "kind": MODEL_WARNING_EVENT,
                "node": self.stage.node,
                "firing": self.stage.firing,
                "attempt": self.stage.attempt,
                "backend": BACKEND,
                "setting": unavailable.setting.name(),
                "requested": unavailable.requested,
                "offered": offered,
                "current": current,
                "message": message,
            })))
            .await;
        let _ = self
            .logs
            .send(StepEvent::Log {
                stream: LogStream::Stderr,
                line:   format!("acp: {message}"),
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_found_by_category_then_id_and_groups_flatten() {
        let options = SessionOptions::from_session_new(&json!({
            "sessionId": "s",
            "configOptions": [
                { "id": "mode", "name": "Mode", "category": "mode", "type": "select",
                  "currentValue": "ask", "options": [{ "value": "ask", "name": "Ask" }] },
                { "id": "fast", "name": "Fast", "type": "boolean", "currentValue": false },
                { "id": "llm", "name": "Model", "category": "model", "type": "select",
                  "currentValue": "m-1", "options": [
                    { "group": "a", "name": "A", "options": [{ "value": "m-1", "name": "One" }] },
                    { "group": "b", "name": "B", "options": [{ "value": "m-2", "name": "Two" }] },
                ] },
                { "id": "effort", "name": "Effort", "category": "something_new",
                  "type": "select", "currentValue": "low",
                  "options": [{ "value": "low", "name": "Low" }, { "value": "x", "name": "Extra" }] },
            ],
        }));
        let model = options.option(Setting::Model).expect("model option");
        assert_eq!(model.id, "llm");
        assert_eq!(
            model
                .choices
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            ["m-1", "m-2"]
        );
        let effort = options.option(Setting::ReasoningEffort).expect("by id");
        assert_eq!(effort.id, "effort");
        assert_eq!(options.effective(), Effective {
            model:            Some("m-1".into()),
            reasoning_effort: Some("low".into()),
        });
    }

    #[test]
    fn a_value_matches_exactly_then_ignoring_case_then_by_name() {
        let option = ConfigOption {
            id:       "model".into(),
            category: None,
            current:  None,
            choices:  vec![
                Choice {
                    value: "OPUS".into(),
                    name:  "Big".into(),
                },
                Choice {
                    value: "opus".into(),
                    name:  "Opus".into(),
                },
                Choice {
                    value: "m-3".into(),
                    name:  "Sonnet".into(),
                },
            ],
        };
        let value = |requested| option.choice(requested).map(|c| c.value.as_str());
        assert_eq!(value("opus"), Some("opus"), "exact before case-insensitive");
        assert_eq!(value("Opus"), Some("OPUS"), "first value ignoring case");
        assert_eq!(value("sonnet"), Some("m-3"), "by name ignoring case");
        assert_eq!(value("haiku"), None);
    }

    #[test]
    fn legacy_models_are_the_model_option_of_an_agent_without_config_options() {
        let options = SessionOptions::from_session_new(&json!({
            "sessionId": "s",
            "models": {
                "availableModels": [
                    { "modelId": "gemini-pro", "name": "Gemini Pro" },
                    { "modelId": "gemini-flash", "name": "Gemini Flash" },
                ],
                "currentModelId": "gemini-flash",
            },
        }));
        assert!(options.option(Setting::Model).is_none());
        assert_eq!(options.effective(), Effective {
            model:            Some("gemini-flash".into()),
            reasoning_effort: None,
        });
        let empty = SessionOptions::from_session_new(&json!({ "sessionId": "s" }));
        assert_eq!(empty.effective(), Effective::default());
    }

    #[test]
    fn an_unavailable_value_names_what_the_agent_offers() {
        let unavailable = Unavailable {
            setting:   Setting::Model,
            requested: "gpt".into(),
            offered:   vec![
                Choice {
                    value: "default".into(),
                    name:  "Default".into(),
                },
                Choice {
                    value: "m-2".into(),
                    name:  "Opus".into(),
                },
            ],
            reason:    Reason::NotOffered,
        };
        assert_eq!(
            unavailable.to_string(),
            "the ACP agent does not offer model `gpt`; it offers: `default`, `m-2` (Opus)"
        );
        let none = Unavailable {
            setting:   Setting::ReasoningEffort,
            requested: "high".into(),
            offered:   Vec::new(),
            reason:    Reason::NoOption,
        };
        assert_eq!(
            none.to_string(),
            "reasoning effort `high` cannot be selected: the ACP agent offers no reasoning \
             effort selection"
        );
    }
}
