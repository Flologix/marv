//! The setup wizard: provider → model → API key. Ports `src/ui/Setup.tsx` (tests: `tests/setup.test.tsx`).
//!
//! Runs on first run, or when OpenRouter has no key, and again via `/setup` (and `/model`, starting
//! at the model step). It renders *in place of the prompt* (pinned at the bottom, below the
//! transcript), not as a separate screen.
//! - Step count "step 2 of 3": the total depends on the provider, so it's only known after step 1.
//! - A key in the environment (`OPENROUTER_API_KEY`) skips the key step and is shown masked.
//! - The key step masks input with `*`; Enter on empty keeps the saved key; a key with whitespace is
//!   refused ("That doesn't look like a key (it contains spaces).").
//! - A custom endpoint belongs to the provider it was set for (the engine drops it on a switch).
//! - Esc or ctrl+c cancels.
//!
//! - #159: a provider that signs in (ChatGPT) has a sign-in step instead of the key step, before the model (its
//!   models are the account's): Enter opens the browser (the engine runs the sign-in, [`SessionPort::sign_in`]),
//!   the step shows the address meanwhile and the outcome after. Already signed in, it offers to keep the sign-in,
//!   sign in again or sign out. Each provider keeps its own saved key (`saved_keys`).
//!
//! What changes in Rust: the config file and the environment stay in the engine. Setup gets a
//! [`SetupContext`] (presets, the saved provider and model, *masked* keys) and answers with a
//! [`SetupAnswer`] whose `api_key: None` means "keep the saved key" (Marv's `finish({})` kept
//! `initial.apiKey`); the engine keeps the endpoint and drops it on a provider switch (Marv's
//! `tidy`/`sameProvider`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Widget};

use super::model_picker::ModelPicker;
use super::select::{Select, SelectItem, wrap_all};
use super::theme;
use crate::view::{
    AccountInfo, ModelInfo, ProviderId, ProviderPreset, SetupAnswer, SetupContext, SetupStart, SignInProgress, SignInTarget,
};

#[cfg(doc)]
use crate::view::SessionPort;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    Provider,
    /// #159: signing in (ChatGPT), before the model.
    SignIn,
    Model,
    ApiKey,
}

/// #159: what to do with the saved sign-ins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInChoice {
    /// Keep the one in use.
    Keep,
    /// Use another saved one that's signed in.
    Switch(String),
    /// Sign in (again) to a saved one.
    Again(String),
    /// Register another account.
    New,
    /// Sign out of the one in use.
    Out,
}

/// #159: where the sign-in step is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInState {
    /// Signed in already: keep it, sign in again, or sign out.
    Choose,
    /// Enter opens the browser.
    Ready,
    /// The browser was sent off (`url` once known): waiting for the person.
    Waiting { url: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupOutcome {
    /// Needs the provider's models: call `SessionPort::load_models`.
    LoadModels(ProviderId),
    /// #159: start the sign-in: call `SessionPort::sign_in`.
    SignIn(ProviderId, SignInTarget),
    /// #159: use another saved sign-in: call `SessionPort::use_account`.
    UseAccount(ProviderId, String),
    /// #159: sign out (setup closes): call `SessionPort::sign_out`.
    SignOut(ProviderId),
    Complete(SetupAnswer),
    Cancel,
}

pub struct Setup {
    pub context: SetupContext,
    pub step: SetupStep,
    pub provider: ProviderId,
    pub providers: Select<ProviderId>,
    pub picker: ModelPicker,
    pub model: String,
    pub key_input: String,
    pub error: Option<String>,
    pub sign_in: SignInState,
    pub sign_in_choices: Select<SignInChoice>,
}

/// The hint beside each provider (Marv's `PROVIDER_ITEMS`).
fn provider_hint(id: &ProviderId) -> &'static str {
    match id {
        ProviderId::OpenRouter => "hundreds of cloud models, one API key",
        ProviderId::Ollama => "models running on this machine, free",
        ProviderId::Zai => "GLM models on the Z.ai GLM Coding Plan you pay for",
        ProviderId::ChatGpt => "sign in and use your ChatGPT Plus or Pro plan",
        ProviderId::Kimi => "Kimi K3 and K2.8 on the Kimi Code membership you pay for",
        ProviderId::DeepSeek => "DeepSeek V4 models with a DeepSeek API key",
        ProviderId::Qwen => "Qwen models on the Alibaba Cloud Coding Plan you pay for",
        ProviderId::Anthropic => "Claude models with your own Anthropic API key",
        ProviderId::LlamaCpp => "a GGUF model on this machine with llama.cpp, free",
        ProviderId::Custom(_) => "your own endpoint, from ~/.marv/config.json",
    }
}

impl Setup {
    /// Starts at the provider step, or at the model step for `/model`. When it starts at the model
    /// step the caller asks for the list ([`Setup::needs_models`]).
    pub fn new(context: SetupContext) -> Self {
        let first = context.presets.first().map_or(ProviderId::OpenRouter, |p| p.id.clone());
        let provider = context.current.as_ref().map_or(first, |(p, _)| p.clone());
        let items =
            context.presets.iter().map(|p| SelectItem::new(p.id.clone(), p.label.clone()).hint(provider_hint(&p.id))).collect();
        let step = if context.start == SetupStart::Model { SetupStep::Model } else { SetupStep::Provider };
        let mut setup = Self {
            providers: Select::new(items, Some(&provider)),
            picker: ModelPicker::default(),
            context,
            step,
            provider,
            model: String::new(),
            key_input: String::new(),
            error: None,
            sign_in: SignInState::Ready,
            sign_in_choices: Select::new(Vec::new(), None),
        };
        setup.picker = ModelPicker::new(setup.initial_model());
        setup
    }

    /// The provider whose models the model step shows, if it's waiting for them.
    pub fn needs_models(&self) -> Option<ProviderId> {
        (self.step == SetupStep::Model && self.picker.models.is_none()).then(|| self.provider.clone())
    }

    pub fn models_loaded(&mut self, models: Result<Vec<ModelInfo>, String>) {
        self.picker.loaded(models);
    }

    fn preset(&self) -> Option<&ProviderPreset> {
        self.context.presets.iter().find(|p| p.id == self.provider)
    }

    fn label(&self) -> String {
        self.preset().map_or_else(String::new, |p| p.label.clone())
    }

    /// This provider's saved key, masked.
    fn saved_key(&self) -> Option<&str> {
        self.context.saved_keys.iter().find(|(p, _)| *p == self.provider).map(|(_, k)| k.as_str())
    }

    /// This provider's saved sign-ins, the one in use first.
    fn accounts(&self) -> Vec<&AccountInfo> {
        self.context.accounts.iter().filter(|(p, _)| *p == self.provider).map(|(_, a)| a).collect()
    }

    /// The one in use, when it's signed in.
    fn signed_in(&self) -> Option<&AccountInfo> {
        self.accounts().into_iter().find(|a| a.active && a.signed_in)
    }

    /// The choices for the saved sign-ins.
    fn account_choices(&self) -> Select<SignInChoice> {
        let mut items = Vec::new();
        let active = self.signed_in();
        if let Some(a) = active {
            items.push(SelectItem::new(SignInChoice::Keep, format!("Keep using {}", a.label)));
        }
        for a in self.accounts().into_iter().filter(|a| Some(*a) != active) {
            items.push(if a.signed_in {
                SelectItem::new(SignInChoice::Switch(a.id.clone()), format!("Switch to {}", a.label))
            } else {
                SelectItem::new(SignInChoice::Again(a.id.clone()), format!("Sign in as {}", a.label))
            });
        }
        if let Some(a) = active {
            items.push(SelectItem::new(SignInChoice::Again(a.id.clone()), format!("Sign in again as {}", a.label)));
        }
        items.push(SelectItem::new(SignInChoice::New, "Use another ChatGPT account"));
        if let Some(a) = active {
            items.push(SelectItem::new(SignInChoice::Out, format!("Sign out of {}", a.label)));
        }
        let first = items.first().map(|i| i.value.clone());
        Select::new(items, first.as_ref())
    }

    fn signs_in(&self) -> bool {
        self.preset().is_some_and(|p| p.sign_in)
    }

    /// The model step, with the provider's list asked for.
    fn open_models(&mut self) -> SetupOutcome {
        self.step = SetupStep::Model;
        self.picker = ModelPicker::new(self.initial_model());
        SetupOutcome::LoadModels(self.provider.clone())
    }

    /// #159: how the sign-in the engine started is going. `Some(LoadModels)` once signed in.
    pub fn sign_in_progress(&mut self, progress: SignInProgress) -> Option<SetupOutcome> {
        if self.step != SetupStep::SignIn {
            return None;
        }
        match progress {
            SignInProgress::Started { url } => {
                self.sign_in = SignInState::Waiting { url: Some(url) };
                None
            }
            SignInProgress::Done(Ok(_)) => {
                self.error = None;
                Some(self.open_models())
            }
            SignInProgress::Done(Err(why)) => {
                // Back to the choices (or Enter to try again): never a dead end.
                self.sign_in = if self.accounts().is_empty() { SignInState::Ready } else { SignInState::Choose };
                self.error = Some(why);
                None
            }
        }
    }

    /// The key found in the environment for this provider, masked.
    fn env_key(&self) -> Option<&str> {
        self.context.env_keys.iter().find(|(p, _)| *p == self.provider).map(|(_, k)| k.as_str())
    }

    fn needs_key_step(&self) -> bool {
        self.preset().is_some_and(|p| p.key_env.is_some()) && self.env_key().is_none()
    }

    fn initial_model(&self) -> Option<String> {
        match &self.context.current {
            Some((p, model)) if *p == self.provider && !model.is_empty() => Some(model.clone()),
            _ => self.preset().map(|p| p.default_model.clone()).filter(|m| !m.is_empty()),
        }
    }

    fn finish(&self, api_key: Option<String>) -> SetupOutcome {
        SetupOutcome::Complete(SetupAnswer { provider: self.provider.clone(), model: self.model.clone(), api_key })
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<SetupOutcome> {
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) {
            return Some(SetupOutcome::Cancel);
        }
        match self.step {
            SetupStep::Provider => {
                self.provider = self.providers.on_key(key)?;
                self.error = None;
                if !self.signs_in() {
                    return Some(self.open_models());
                }
                self.step = SetupStep::SignIn;
                self.sign_in = if self.accounts().is_empty() { SignInState::Ready } else { SignInState::Choose };
                self.sign_in_choices = self.account_choices();
                None
            }
            SetupStep::SignIn => match self.sign_in {
                SignInState::Choose => {
                    let choice = self.sign_in_choices.on_key(key)?;
                    self.error = None;
                    let provider = self.provider.clone();
                    match choice {
                        SignInChoice::Keep => return Some(self.open_models()),
                        SignInChoice::Out => return Some(SetupOutcome::SignOut(provider)),
                        _ => {}
                    }
                    self.sign_in = SignInState::Waiting { url: None };
                    Some(match choice {
                        SignInChoice::Switch(id) => SetupOutcome::UseAccount(provider, id),
                        SignInChoice::Again(id) => SetupOutcome::SignIn(provider, SignInTarget::Account(id)),
                        _ => SetupOutcome::SignIn(provider, SignInTarget::New),
                    })
                }
                SignInState::Ready if key.code == KeyCode::Enter => {
                    self.error = None;
                    self.sign_in = SignInState::Waiting { url: None };
                    Some(SetupOutcome::SignIn(self.provider.clone(), SignInTarget::Current))
                }
                _ => None,
            },
            SetupStep::Model => {
                let model = self.picker.on_key(key)?;
                self.model = model;
                let keep_saved = self.context.start == SetupStart::Model && self.saved_key().is_some();
                if self.needs_key_step() && !keep_saved {
                    self.step = SetupStep::ApiKey;
                    None
                } else {
                    Some(self.finish(None))
                }
            }
            SetupStep::ApiKey => match key.code {
                KeyCode::Enter => {
                    let value = self.key_input.trim().to_string();
                    if value.is_empty() && self.saved_key().is_some() {
                        return Some(self.finish(None)); // Enter on empty keeps the saved key
                    }
                    if value.is_empty() {
                        self.error = Some("Paste your API key, or press Esc to cancel.".into());
                    } else if value.chars().any(char::is_whitespace) {
                        self.error = Some("That doesn't look like a key (it contains spaces).".into());
                    } else {
                        return Some(self.finish(Some(value)));
                    }
                    None
                }
                KeyCode::Backspace => {
                    self.key_input.pop();
                    self.error = None;
                    None
                }
                KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                    self.key_input.push(c);
                    self.error = None;
                    None
                }
                _ => None,
            },
        }
    }

    /// A paste (bracketed, so one event): only the API key field takes it. A key has no whitespace, so a
    /// trailing newline or a line break from the copy is dropped rather than refused. False if not taken.
    pub fn paste(&mut self, text: &str) -> bool {
        if self.step != SetupStep::ApiKey {
            return false;
        }
        let key: String = text.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect();
        if !key.is_empty() {
            self.key_input.push_str(&key);
            self.error = None;
        }
        true
    }

    fn steps(&self) -> Vec<SetupStep> {
        let mut steps = vec![SetupStep::Provider];
        if self.signs_in() {
            steps.push(SetupStep::SignIn);
        }
        steps.push(SetupStep::Model);
        if self.needs_key_step() {
            steps.push(SetupStep::ApiKey);
        }
        steps
    }

    /// The box's content, unwrapped.
    pub fn lines(&self) -> Vec<Line<'static>> {
        let dim = Style::new().fg(theme::DIM);
        let accent = Style::new().fg(theme::ACCENT);
        let from_model = self.context.start == SetupStart::Model;
        let title = if from_model { format!("Switch {} model", self.label()) } else { "Marv setup".to_string() };
        let mut head = vec![Span::styled(title, accent.add_modifier(Modifier::BOLD))];
        if !from_model {
            let steps = self.steps();
            let at = steps.iter().position(|s| *s == self.step).map_or(1, |i| i + 1);
            // The total depends on the provider, so it's only known after step 1.
            let of = if self.step == SetupStep::Provider { String::new() } else { format!(" of {}", steps.len()) };
            head.push(Span::styled(format!("  step {at}{of}"), dim));
        }
        let mut lines = vec![Line::from(head), Line::default()];
        match self.step {
            SetupStep::Provider => {
                lines.push(Line::raw("Which AI provider should Marv use?"));
                lines.extend(self.providers.render());
            }
            SetupStep::SignIn => {
                // OpenAI's UI guidelines for its sign-in name the action "Continue with ChatGPT".
                lines.push(Line::raw(format!("Continue with {}", self.label())));
                lines.push(Line::styled(
                    "Your plan pays for Marv's requests, within its usage limits. The sign-in is saved to ~/.marv/chatgpt.json, readable only by you.",
                    dim,
                ));
                match &self.sign_in {
                    SignInState::Choose => {
                        if let Some(a) = self.signed_in() {
                            lines.push(Line::styled(format!("Signed in as {}.", a.label), dim));
                        }
                        lines.extend(self.sign_in_choices.render());
                    }
                    SignInState::Ready => lines.push(Line::raw("Press Enter to continue with ChatGPT in your browser.")),
                    SignInState::Waiting { url: None } => lines.push(Line::styled("Opening your browser…", dim)),
                    SignInState::Waiting { url: Some(url) } => {
                        lines.push(Line::raw("Finish signing in in your browser. If it didn't open, go to:"));
                        lines.push(Line::styled(url.clone(), accent));
                    }
                }
                if let Some(error) = &self.error {
                    lines.push(Line::styled(error.clone(), Style::new().fg(theme::ERROR)));
                }
            }
            SetupStep::Model => {
                lines.push(Line::raw("Which model?"));
                lines.extend(self.picker.lines());
                if let (Some(key), Some(var)) = (self.env_key(), self.preset().and_then(|p| p.key_env.clone())) {
                    lines.push(Line::styled(format!("Using {var} from your environment ({key})."), dim));
                }
            }
            SetupStep::ApiKey => {
                lines.push(Line::raw(format!("Paste your {} API key:", self.label())));
                let url = self.preset().and_then(|p| p.key_url.clone()).unwrap_or_default();
                lines.push(Line::styled(
                    format!("Get one at {url}. It's saved to ~/.marv/config.json, readable only by you."),
                    dim,
                ));
                if let Some(saved) = self.saved_key() {
                    lines.push(Line::styled(format!("Press Enter to keep the current key ({saved})."), dim));
                }
                lines.push(Line::from(vec![
                    Span::styled("> ", accent),
                    Span::raw("*".repeat(self.key_input.chars().count())),
                    Span::styled(" ", Style::new().add_modifier(Modifier::REVERSED)),
                ]));
                if let Some(error) = &self.error {
                    lines.push(Line::styled(error.clone(), Style::new().fg(theme::ERROR)));
                }
            }
        }
        lines.push(Line::default());
        let keys = match (self.step, &self.sign_in) {
            (SetupStep::ApiKey, _) => "Enter to save",
            (SetupStep::SignIn, SignInState::Ready) => "Enter to continue with ChatGPT",
            (SetupStep::SignIn, SignInState::Waiting { .. }) => "Waiting for the browser",
            _ => "↑/↓ to move · Enter to choose",
        };
        lines.push(Line::styled(format!("{keys} · Esc to cancel"), dim));
        lines
    }

    /// Rows it needs at `width` (the bottom panel sizes itself to this).
    pub fn height(&self, width: u16) -> u16 {
        wrap_all(&self.lines(), width.saturating_sub(4)).len() as u16 + 2
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(theme::ACCENT))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        block.render(area, buf);
        for (i, line) in wrap_all(&self.lines(), inner.width).iter().enumerate().take(inner.height as usize) {
            buf.set_line(inner.x, inner.y + i as u16, line, inner.width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presets() -> Vec<ProviderPreset> {
        vec![
            ProviderPreset {
                id: ProviderId::OpenRouter,
                label: "OpenRouter".into(),
                key_env: Some("OPENROUTER_API_KEY".into()),
                key_url: Some("openrouter.ai/settings/keys".into()),
                default_model: "anthropic/claude-sonnet-5.5".into(),
                sign_in: false,
            },
            ProviderPreset {
                id: ProviderId::Ollama,
                label: "Ollama".into(),
                key_env: None,
                key_url: None,
                default_model: String::new(),
                sign_in: false,
            },
        ]
    }

    fn models(provider: ProviderId) -> Vec<ModelInfo> {
        let m = |id: &str, tools: bool, price: Option<(f64, f64)>, local: bool| ModelInfo {
            id: id.into(),
            tools: Some(tools),
            price_in: price.map(|p| p.0),
            price_out: price.map(|p| p.1),
            local,
            ..Default::default()
        };
        match provider {
            ProviderId::OpenRouter => vec![
                m("anthropic/claude-sonnet-5.5", true, Some((2.0, 10.0)), false),
                m("deepseek/deepseek-v4.1-flash", true, Some((0.3, 1.2)), false),
                m("z-ai/glm-5.3", true, Some((0.22, 3.39)), false),
            ],
            ProviderId::Ollama => vec![m("qwen3.5:9b", true, None, true), m("tiny:1b", false, None, true)],
            ProviderId::Zai => vec![m("glm-5.3", true, None, false), m("glm-5.3-flash", true, None, false)],
            ProviderId::ChatGpt => vec![m("gpt-6.1-sol", true, None, false)],
            ProviderId::Kimi => vec![m("kimi-for-coding", true, None, false)],
            ProviderId::DeepSeek => vec![m("deepseek-flash", true, None, false)],
            ProviderId::Qwen => vec![m("qwen3.7-plus", true, None, false)],
            ProviderId::Anthropic => vec![m("claude-opus-5-5", true, Some((4.0, 20.0)), false)],
            ProviderId::LlamaCpp => vec![m("/models/qwen3.5-9b-q4_k_m.gguf", true, None, true)],
            ProviderId::Custom(_) => vec![m("acme-large", true, None, false)],
        }
    }

    fn context(start: SetupStart) -> SetupContext {
        SetupContext { start, presets: presets(), current: None, saved_keys: vec![], accounts: vec![], env_keys: vec![] }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Presses keys, answering LoadModels like the engine would; returns the last outcome.
    fn press(setup: &mut Setup, keys: &[KeyCode]) -> Option<SetupOutcome> {
        let mut last = None;
        for &code in keys {
            last = setup.on_key(key(code));
            if let Some(SetupOutcome::LoadModels(p)) = &last {
                setup.models_loaded(Ok(models(p.clone())));
            }
        }
        last
    }

    fn typed(setup: &mut Setup, text: &str) {
        for c in text.chars() {
            setup.on_key(key(KeyCode::Char(c)));
        }
    }

    fn frame(setup: &Setup) -> String {
        setup.lines().iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")
    }

    fn answer(provider: ProviderId, model: &str, api_key: Option<&str>) -> Option<SetupOutcome> {
        Some(SetupOutcome::Complete(SetupAnswer { provider, model: model.into(), api_key: api_key.map(Into::into) }))
    }

    #[test]
    fn openrouter_provider_then_filtered_model_then_key() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        assert!(frame(&setup).contains("Which AI provider"));
        assert!(frame(&setup).contains("step 1"));
        assert!(!frame(&setup).contains("step 1 of"));
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), Some(SetupOutcome::LoadModels(ProviderId::OpenRouter))); // OpenRouter (default)

        assert!(frame(&setup).contains("Which model?"));
        assert!(frame(&setup).contains("step 2 of 3"));
        assert!(frame(&setup).contains("$2 / $10"));
        typed(&mut setup, "deep");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None);

        assert!(frame(&setup).contains("Paste your OpenRouter API key"));
        typed(&mut setup, "sk-or-secret");
        assert!(!frame(&setup).contains("sk-or-secret")); // input is masked
        assert!(frame(&setup).contains("> ************"));
        assert_eq!(
            press(&mut setup, &[KeyCode::Enter]),
            answer(ProviderId::OpenRouter, "deepseek/deepseek-v4.1-flash", Some("sk-or-secret"))
        );
    }

    #[test]
    fn skips_the_key_step_when_openrouter_api_key_is_set() {
        let mut setup = Setup::new(SetupContext {
            env_keys: vec![(ProviderId::OpenRouter, "sk-or-from…3456".into())],
            ..context(SetupStart::FirstRun)
        });
        press(&mut setup, &[KeyCode::Enter]);
        assert!(frame(&setup).contains("Using OPENROUTER_API_KEY from your environment (sk-or-from…3456)."));
        assert!(frame(&setup).contains("step 2 of 2"));
        // The default model is highlighted.
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::OpenRouter, "anthropic/claude-sonnet-5.5", None));
    }

    #[test]
    fn ollama_lists_local_models_flags_ones_without_tools_needs_no_key() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        assert_eq!(press(&mut setup, &[KeyCode::Down, KeyCode::Enter]), Some(SetupOutcome::LoadModels(ProviderId::Ollama)));
        assert!(frame(&setup).contains("qwen3.5:9b"));
        assert!(frame(&setup).contains("no tool support"));
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::Ollama, "qwen3.5:9b", None));
    }

    #[test]
    fn enter_with_no_matches_uses_the_typed_text_as_a_model_id() {
        let mut setup =
            Setup::new(SetupContext { env_keys: vec![(ProviderId::OpenRouter, "****".into())], ..context(SetupStart::FirstRun) });
        press(&mut setup, &[KeyCode::Enter]);
        typed(&mut setup, "acme/brand-new-model");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::OpenRouter, "acme/brand-new-model", None));
    }

    #[test]
    fn a_failed_model_list_still_lets_you_type_an_id() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        assert_eq!(setup.on_key(key(KeyCode::Down)), None);
        assert_eq!(setup.on_key(key(KeyCode::Enter)), Some(SetupOutcome::LoadModels(ProviderId::Ollama)));
        setup.models_loaded(Err("connection refused".into()));
        assert!(frame(&setup).contains("Couldn't load models: connection refused"));
        typed(&mut setup, "llama3:8b");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::Ollama, "llama3:8b", None));
    }

    #[test]
    fn only_real_providers_are_offered() {
        let f = frame(&Setup::new(context(SetupStart::FirstRun)));
        assert!(f.contains("OpenRouter · hundreds of cloud models, one API key"));
        assert!(f.contains("Ollama · models running on this machine, free"));
        assert!(!f.contains("Echo"));
    }

    #[test]
    fn enter_on_an_empty_key_keeps_the_saved_one() {
        let mut setup = Setup::new(SetupContext {
            current: Some((ProviderId::OpenRouter, "z-ai/glm-5.3".into())),
            saved_keys: vec![(ProviderId::OpenRouter, "sk-or-save…0000".into())],
            ..context(SetupStart::Reconfigure)
        });
        press(&mut setup, &[KeyCode::Enter, KeyCode::Enter]); // provider, model (current one highlighted)
        assert!(frame(&setup).contains("Press Enter to keep the current key (sk-or-save…0000)."));
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::OpenRouter, "z-ai/glm-5.3", None));
    }

    #[test]
    fn a_key_with_spaces_or_no_key_is_refused() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        press(&mut setup, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None);
        assert!(frame(&setup).contains("Paste your API key, or press Esc to cancel."));
        typed(&mut setup, "sk or");
        assert!(!frame(&setup).contains("Paste your API key, or")); // typing clears the error
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None);
        assert!(frame(&setup).contains("That doesn't look like a key (it contains spaces)."));
    }

    #[test]
    fn a_pasted_key_fills_the_field_without_its_newline() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        assert!(!setup.paste("sk-or-early")); // the provider list doesn't take a paste
        press(&mut setup, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None);
        assert!(setup.paste("sk-or-v1-abc\r\n123\n"));
        assert!(!frame(&setup).contains("Paste your API key, or")); // the paste clears the error
        assert_eq!(
            press(&mut setup, &[KeyCode::Enter]),
            answer(ProviderId::OpenRouter, "anthropic/claude-sonnet-5.5", Some("sk-or-v1-abc123"))
        );
    }

    #[test]
    fn model_mode_just_the_picker_keeps_the_key_and_endpoint() {
        let mut setup =
            Setup::new(SetupContext { current: Some((ProviderId::Ollama, "tiny:1b".into())), ..context(SetupStart::Model) });
        assert_eq!(setup.needs_models(), Some(ProviderId::Ollama));
        setup.models_loaded(Ok(models(ProviderId::Ollama)));
        assert_eq!(setup.needs_models(), None);
        assert!(frame(&setup).contains("Switch Ollama model"));
        assert!(!frame(&setup).contains("step"));
        assert!(frame(&setup).contains("❯ tiny:1b"));
        typed(&mut setup, "qwen");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::Ollama, "qwen3.5:9b", None));
    }

    /// #159: the plans, when the engine offers them.
    fn with_plans(start: SetupStart) -> SetupContext {
        let mut presets = presets();
        presets.insert(
            1,
            ProviderPreset {
                id: ProviderId::Zai,
                label: "Z.ai Coding Plan".into(),
                key_env: Some("ZAI_API_KEY".into()),
                key_url: Some("z.ai/manage-apikey/apikey-list".into()),
                default_model: "glm-5.3".into(),
                sign_in: false,
            },
        );
        presets.insert(
            2,
            ProviderPreset {
                id: ProviderId::ChatGpt,
                label: "ChatGPT".into(),
                key_env: None,
                key_url: None,
                default_model: String::new(),
                sign_in: true,
            },
        );
        SetupContext { presets, ..context(start) }
    }

    /// #159: the Coding Plan asks for its own key: OpenRouter's saved key isn't offered for it.
    #[test]
    fn the_zai_plan_asks_for_its_own_key() {
        let mut setup = Setup::new(SetupContext {
            saved_keys: vec![(ProviderId::OpenRouter, "sk-or-save…0000".into())],
            ..with_plans(SetupStart::Reconfigure)
        });
        assert!(frame(&setup).contains("Z.ai Coding Plan · GLM models on the Z.ai GLM Coding Plan you pay for"));
        assert_eq!(press(&mut setup, &[KeyCode::Down, KeyCode::Enter]), Some(SetupOutcome::LoadModels(ProviderId::Zai)));
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None);
        let shown = frame(&setup);
        assert!(shown.contains("Paste your Z.ai Coding Plan API key") && shown.contains("z.ai/manage-apikey/apikey-list"));
        assert!(!shown.contains("sk-or-save"), "another provider's key isn't offered");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), None, "an empty key isn't kept from another provider");
        typed(&mut setup, "zai-key");
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::Zai, "glm-5.3", Some("zai-key")));
    }

    /// #159: ChatGPT signs in (the engine runs it), then shows the account's models; no key step.
    #[test]
    fn chatgpt_signs_in_before_the_model() {
        let mut setup = Setup::new(with_plans(SetupStart::FirstRun));
        assert_eq!(press(&mut setup, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter]), None);
        assert!(frame(&setup).contains("Press Enter to continue with ChatGPT in your browser."));
        assert!(frame(&setup).contains("step 2 of 3"));
        assert_eq!(setup.on_key(key(KeyCode::Enter)), Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::Current)));
        assert_eq!(setup.on_key(key(KeyCode::Enter)), None, "waiting: Enter does nothing");
        setup.sign_in_progress(SignInProgress::Started { url: "https://auth.openai.com/api/accounts/authorize?x".into() });
        assert!(frame(&setup).contains("https://auth.openai.com/api/accounts/authorize?x"));
        // A failed sign-in says why and can be tried again.
        assert_eq!(setup.sign_in_progress(SignInProgress::Done(Err("the sign-in timed out".into()))), None);
        assert!(frame(&setup).contains("the sign-in timed out"));
        assert_eq!(setup.on_key(key(KeyCode::Enter)), Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::Current)));
        assert_eq!(
            setup.sign_in_progress(SignInProgress::Done(Ok("ada@example.com".into()))),
            Some(SetupOutcome::LoadModels(ProviderId::ChatGpt))
        );
        setup.models_loaded(Ok(models(ProviderId::ChatGpt)));
        assert_eq!(press(&mut setup, &[KeyCode::Enter]), answer(ProviderId::ChatGpt, "gpt-6.1-sol", None));
    }

    /// #159: saved sign-ins: keep the one in use, switch to another, sign in again, add another account, sign out.
    #[test]
    fn saved_sign_ins_can_be_kept_switched_renewed_added_or_signed_out() {
        let account = |id: &str, label: &str, signed_in, active| {
            (ProviderId::ChatGpt, AccountInfo { id: id.into(), label: label.into(), signed_in, active })
        };
        let context = || SetupContext {
            accounts: vec![
                account("c1", "ada@example.com", true, true),
                account("c2", "bob@example.com", true, false),
                account("c3", "eve@example.com", false, false),
            ],
            ..with_plans(SetupStart::Reconfigure)
        };
        let pick = |downs: usize| {
            let mut setup = Setup::new(context());
            press(&mut setup, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter]);
            for _ in 0..downs {
                setup.on_key(key(KeyCode::Down));
            }
            let outcome = setup.on_key(key(KeyCode::Enter));
            (frame(&setup), outcome)
        };
        assert_eq!(pick(0).1, Some(SetupOutcome::LoadModels(ProviderId::ChatGpt)));
        let mut setup = Setup::new(context());
        press(&mut setup, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter]);
        let shown = frame(&setup);
        for line in [
            "Keep using ada@example.com",
            "Switch to bob@example.com",
            "Sign in as eve@example.com",
            "Sign in again as ada@example.com",
            "Use another ChatGPT account",
            "Sign out of ada@example.com",
        ] {
            assert!(shown.contains(line), "{line}: {shown}");
        }
        assert_eq!(pick(1).1, Some(SetupOutcome::UseAccount(ProviderId::ChatGpt, "c2".into())));
        assert_eq!(pick(2).1, Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::Account("c3".into()))));
        assert_eq!(pick(3).1, Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::Account("c1".into()))));
        assert_eq!(pick(4).1, Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::New)));
        assert_eq!(pick(5).1, Some(SetupOutcome::SignOut(ProviderId::ChatGpt)));
    }

    /// #159 review: signed out of every saved account, the choices still offer signing in and another account; a
    /// failed sign-in goes back to them.
    #[test]
    fn signed_out_is_never_a_dead_end() {
        let mut setup = Setup::new(SetupContext {
            accounts: vec![(
                ProviderId::ChatGpt,
                AccountInfo { id: "c1".into(), label: "ada@example.com".into(), signed_in: false, active: true },
            )],
            ..with_plans(SetupStart::Reconfigure)
        });
        press(&mut setup, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter]);
        let shown = frame(&setup);
        assert!(shown.contains("Sign in as ada@example.com") && shown.contains("Use another ChatGPT account"), "{shown}");
        assert_eq!(
            setup.on_key(key(KeyCode::Enter)),
            Some(SetupOutcome::SignIn(ProviderId::ChatGpt, SignInTarget::Account("c1".into())))
        );
        setup.sign_in_progress(SignInProgress::Done(Err("OpenAI no longer knows this Marv's registration".into())));
        assert!(frame(&setup).contains("Use another ChatGPT account"));
        assert_eq!(setup.sign_in, SignInState::Choose);
    }

    #[test]
    fn esc_or_ctrl_c_cancels() {
        let mut setup = Setup::new(context(SetupStart::FirstRun));
        assert_eq!(setup.on_key(key(KeyCode::Esc)), Some(SetupOutcome::Cancel));
        assert_eq!(setup.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), Some(SetupOutcome::Cancel));
    }

    #[test]
    fn renders_in_a_box_sized_to_its_content() {
        let setup = Setup::new(context(SetupStart::FirstRun));
        let area = Rect::new(0, 0, 60, setup.height(60));
        let mut buf = Buffer::empty(area);
        setup.render(area, &mut buf);
        let last = (0..60).map(|x| buf[(x, area.height - 1)].symbol()).collect::<String>();
        assert!(last.starts_with('╰'));
        let footer = (0..60).map(|x| buf[(x, area.height - 2)].symbol()).collect::<String>();
        assert!(footer.contains("↑/↓ to move · Enter to choose · Esc to cancel"));
    }
}
