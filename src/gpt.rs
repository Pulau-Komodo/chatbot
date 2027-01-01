//! I used this as a starting point: https://github.com/Maxuss/chatgpt_rs Copyright (c) 2022 Maksim Petrov
//! But there is almost nothing left of it.

use reqwest::{
	Url,
	header::{AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serenity::all::{RoleId, UserId};
use sqlx::{Pool, Sqlite};
use std::{collections::HashMap, fmt::Display};

use crate::{
	allowances::{Allowance, spend_allowance},
	config::{Config, CustomApiKeys},
	conversations::{Conversation, MessageIds, get_message_personality},
	message_commands::MessageCommand,
	one_off_response::OneOffCommand,
	response_styles::{Personality, PersonalityPreset, extract_custom},
	user_settings::{get_model_setting, get_user_personality},
};

const TEMPERATURE: f32 = 0.5;
const MAX_TOKENS: u32 = 400;
const MAX_TOKENS_REASONING: u32 = MAX_TOKENS * 8;

// The client that operates the GPT API
#[derive(Debug, Clone)]
pub struct Gpt {
	client: reqwest::Client,
	api_url: Url,
	authorization_header: HeaderValue,
	custom_authorization_headers: HashMap<UserId, HeaderValue>,
	config: Config,
}

impl Gpt {
	/// Constructs a new GPT API client with provided API key and URL.
	///
	/// `api_url` is the URL of the /v1/chat/completions endpoint. Can be used to set a proxy.
	pub fn new<S>(
		api_key: S,
		api_url: Option<Url>,
		config: Config,
		custom_api_keys: CustomApiKeys,
	) -> Result<Self, ()>
	where
		S: Display,
	{
		let api_url = api_url
			.unwrap_or_else(|| Url::parse("https://api.openai.com/v1/chat/completions").unwrap());

		let authorization_header =
			HeaderValue::from_bytes(format!("Bearer {api_key}").as_bytes()).unwrap();
		let client = reqwest::ClientBuilder::new()
			.timeout(core::time::Duration::from_secs(120))
			.build()
			.unwrap();

		Ok(Self {
			client,
			api_url,
			authorization_header,
			custom_authorization_headers: custom_api_keys.into_headers(),
			config,
		})
	}

	/// Convenience method for sending a specific system message and user message with the default model, as well as charging the cost to the user and returning what it was. It replies with only the first message choice.
	///
	/// I'm calling this an internal query because it's meant for custom queries not written by the user, and also not necessarily output to the user.
	pub async fn internal_query(
		&self,
		database: &Pool<Sqlite>,
		system_message: &str,
		user_message: &str,
		user_id: UserId,
		custom_authorization_header: Option<&HeaderValue>,
	) -> Result<(MessageChoice, Allowance), String> {
		let model = self.default_model();

		let (mut response, _) = self
			.send_with_model(
				&Conversation::new(system_message, user_message),
				model,
				ReasoningEffort::None,
				custom_authorization_header,
			)
			.await?;

		let cost = spend_allowance(
			database,
			user_id,
			response.usage,
			model,
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;

		let message = response.message_choices.swap_remove(0);

		Ok((message, cost.spent))
	}

	/// Same as `send` but a nicer, more specific interface. Plus it resolves the reasoning effort to one actually available for the model, and returns which it resolved to.
	pub async fn send_with_model(
		&self,
		history: &Conversation,
		model: &GptModel,
		reasoning_effort: ReasoningEffort,
		custom_authorization_header: Option<&HeaderValue>,
	) -> Result<(CompletionResponse, ReasoningEffort), String> {
		let reasoning_effort = model.get_reasoning_effort(reasoning_effort);

		let response = self
			.send(
				history,
				model.name(),
				model.api_version(),
				Some(reasoning_effort),
				custom_authorization_header.unwrap_or(self.authorization_header()),
			)
			.await?;

		Ok((response, reasoning_effort))
	}

	/// Sends a conversation to the API and gets the next message.
	pub async fn send(
		&self,
		history: &Conversation,
		model: &str,
		api_version: u32,
		reasoning_effort: Option<ReasoningEffort>,
		authorization_header: &HeaderValue,
	) -> Result<CompletionResponse, String> {
		let response = self
			.client
			.post(self.api_url.clone())
			.header(AUTHORIZATION, authorization_header)
			.json(
				&CompletionRequest::new(model, api_version, reasoning_effort)
					.with_messages(history),
			)
			.send()
			.await
			.map_err(|error| {
				println!("{error}");
				String::from("Boop beep, problem sending request.")
			})?;

		let response = response.json_or_raw().await.map_err(|err| {
			println!("{err}");
			String::from("Bloop bloop, unknown error")
		})?;

		// let (response, text) = response.json_and_text().await;
		// println!("{text}");
		// println!("{response:?}");

		match response {
			ServerResponse::Error { error } => {
				eprintln!("Backend error: {}, {}", error.message, error.error_type);
				let text = match error.error_type.as_str() {
					"insufficient_quota" => "Boop bloop, out of credit.",
					"server_error" => "Boop bloop, server error.",
					"requests" => "Beep bloop, probably rate-limited.",
					_ => "Boop bloop, unknown error",
				};
				Err(String::from(text))
			}
			ServerResponse::Completion(completion) => {
				// This is just here because I want to understand better when/if these ever come up. Reasoning excluded because that happens all the time now that I support it.
				if [
					completion
						.usage
						.completion_tokens_details
						.accepted_prediction_tokens,
					completion
						.usage
						.completion_tokens_details
						.rejected_prediction_tokens,
					completion.usage.completion_tokens_details.audio_tokens,
					completion.usage.completion_tokens_details.audio_tokens,
					completion.usage.prompt_tokens_details.audio_tokens,
					completion.usage.prompt_tokens_details.cached_tokens,
				]
				.iter()
				.any(|tokens| *tokens != 0)
				{
					println!("Some of the fancier token costs included in response:");
					println!("{}", completion.message_choices[0].message.content);
					println!("{:?}", completion.usage);
				}
				Ok(completion)
			}
		}
	}
	pub fn authorization_header(&self) -> &HeaderValue {
		&self.authorization_header
	}
	pub fn custom_authorization_header(&self, user: UserId) -> Option<&HeaderValue> {
		self.custom_authorization_headers.get(&user)
	}
	pub fn daily_allowance(&self) -> u32 {
		self.config.daily_allowance
	}
	pub fn accrual_days(&self) -> f32 {
		self.config.accrual_days
	}
	pub fn get_model_by_name(&self, name: &str) -> Option<&GptModel> {
		self.config
			.models
			.iter()
			.chain(&self.config.search_models)
			.find(|model| model.name() == name)
	}
	pub fn default_model(&self) -> &GptModel {
		&self.config.default_model
	}
	/// The available models.
	pub fn models(&self) -> &Vec<GptModel> {
		&self.config.models
	}
	pub fn get_personality_by_name<'a>(&'a self, name: &str) -> Option<Personality<'a>> {
		if let Some(message) = extract_custom(name) {
			Some(Personality::Custom(message.to_string()))
		} else {
			self.config
				.personalities
				.iter()
				.find(|personality| personality.name() == name)
				.map(Personality::Preset)
		}
	}
	pub fn default_personality(&self) -> &PersonalityPreset {
		self.config.personalities.first().unwrap() // There should always be at least one personality, enforced on creating `Config`.
	}
	pub fn personalities(&self) -> &Vec<PersonalityPreset> {
		&self.config.personalities
	}
	pub fn get_command_by_name(&self, name: &str) -> Option<CommandKind<'_>> {
		self.get_one_off_by_name(name)
			.map(CommandKind::OneOffCommand)
			.or_else(|| {
				self.get_message_command_by_name(name)
					.map(CommandKind::MessageCommand)
			})
	}
	fn get_one_off_by_name(&self, name: &str) -> Option<&OneOffCommand> {
		self.config
			.one_offs
			.iter()
			.find(|one_off| one_off.name() == name)
	}
	fn get_message_command_by_name(&self, name: &str) -> Option<&MessageCommand> {
		self.config
			.message_commands
			.iter()
			.find(|message_command| message_command.name() == name)
	}
	pub fn one_offs(&self) -> &Vec<OneOffCommand> {
		&self.config.one_offs
	}
	pub fn message_commands(&self) -> &[MessageCommand] {
		&self.config.message_commands
	}
	pub fn prototyping_roles(&self) -> &Vec<RoleId> {
		&self.config.prototyping_roles
	}
	/// Get the user's set personality, or the default one if none was set.
	pub async fn get_user_personality<'l>(
		&'l self,
		database: &Pool<Sqlite>,
		user_id: UserId,
	) -> Personality<'l> {
		get_user_personality(database, user_id)
			.await
			.and_then(|name| self.get_personality_by_name(&name))
			.unwrap_or(Personality::Preset(self.default_personality()))
	}
	/// Get the user's set model, or the default if none was set.
	pub async fn get_user_model(&self, database: &Pool<Sqlite>, user_id: UserId) -> &GptModel {
		get_model_setting(database, user_id)
			.await
			.and_then(|name| self.get_model_by_name(&name))
			.unwrap_or(self.default_model())
	}
	/// Get the message's personality from the database, or default if the personality is not found in config.
	pub async fn get_message_personality(
		&'_ self,
		database: &Pool<Sqlite>,
		parent: MessageIds,
	) -> Personality<'_> {
		get_message_personality(database, parent)
			.await
			.and_then(|per| self.get_personality_by_name(&per))
			.unwrap_or(Personality::Preset(self.default_personality()))
	}
}

pub enum CommandKind<'l> {
	OneOffCommand(&'l OneOffCommand),
	MessageCommand(&'l MessageCommand),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GptModel {
	name: String,
	friendly_name: String,
	input_cost: u32,
	output_cost: u32,
	api_version: u32,
	#[serde(default)]
	reasoning_effort_levels: Vec<ReasoningEffort>,
	#[serde(default)]
	is_default: bool,
}

impl GptModel {
	/// Name as used by the API and the database.
	pub fn name(&self) -> &str {
		&self.name
	}
	/// Name to display to users.
	pub fn friendly_name(&self) -> &str {
		&self.friendly_name
	}
	/// Get the cost of a query in nanodollars.
	pub fn get_cost(&self, tokens: TokenUsage) -> u32 {
		self.input_cost * tokens.prompt_tokens + self.output_cost * tokens.completion_tokens
	}
	/// Get a description of the cost of this model.
	pub fn get_cost_description(&self) -> String {
		format!(
			"{}$ per 1M input tokens, {}$ per 1M output tokens",
			self.input_cost as f32 / 1000.0,
			self.output_cost as f32 / 1000.0
		)
	}
	/// Get a brief description of the cost of this model.
	pub fn get_brief_cost_description(&self) -> String {
		format!(
			"{}$/1M in, {}$/1M out",
			self.input_cost as f32 / 1000.0,
			self.output_cost as f32 / 1000.0
		)
	}
	pub fn api_version(&self) -> u32 {
		self.api_version
	}
	pub fn sort_reasoning_effort_levels(&mut self) {
		self.reasoning_effort_levels.sort();
	}
	/// The highest enabled reasoning effort level that is <= the target.
	pub fn get_reasoning_effort(&self, target: ReasoningEffort) -> ReasoningEffort {
		self.reasoning_effort_levels
			.iter()
			.rev()
			.find(|effort| **effort <= target)
			.copied()
			.unwrap_or_default()
	}
	pub fn is_default(&self) -> bool {
		self.is_default
	}
	/// For unit tests.
	pub fn _placeholder() -> Self {
		Self {
			name: "placeholder".to_string(),
			friendly_name: "Placeholder".to_string(),
			input_cost: 100,
			output_cost: 200,
			api_version: 2,
			reasoning_effort_levels: Vec::new(),
			is_default: false,
		}
	}
}

/// A role of a message sender, can be:
/// - `System`, for starting system message, that sets the tone of model
/// - `Assistant`, for messages sent by GPT
/// - `User`, for messages sent by user
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize, Eq, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Role {
	/// A system message, automatically sent at the start to set the tone of the model
	System,
	/// A developer message. "With o1 models and newer, `developer` messages replace the previous `system` messages."
	Developer,
	/// A message sent by GPT
	Assistant,
	/// A message sent by the user
	User,
}

/// Container for the sent/received GPT messages
#[derive(Debug, Clone, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ChatMessage {
	/// Role of message sender
	pub role: Role,
	/// Actual content of the message
	pub content: String,
	/// "Provides the model information to differentiate between participants of the same role."
	pub name: Option<String>,
}

impl ChatMessage {
	pub fn system(content: impl Into<String>) -> Self {
		Self {
			role: Role::Developer,
			content: content.into(),
			name: None,
		}
	}
	pub fn assistant(content: impl Into<String>) -> Self {
		Self {
			role: Role::Assistant,
			content: content.into(),
			name: None,
		}
	}
	pub fn user(content: impl Into<String>, name: Option<String>) -> Self {
		Self {
			role: Role::User,
			content: content.into(),
			name,
		}
	}
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, PartialOrd, Eq, Ord, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
	#[default]
	None,
	Minimal,
	Low,
	Medium,
	High,
	XHigh,
	Max,
}

impl ReasoningEffort {
	pub fn as_str(&self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Minimal => "minimal",
			Self::Low => "low",
			Self::Medium => "medium",
			Self::High => "high",
			Self::XHigh => "xhigh",
			Self::Max => "max",
		}
	}
	pub fn from_str(str: &str) -> Option<Self> {
		let effort = match str {
			"none" => Self::None,
			"minimal" => Self::Minimal,
			"low" => Self::Low,
			"medium" => Self::Medium,
			"high" => Self::High,
			"xhigh" => Self::XHigh,
			"max" => Self::Max,
			_ => return None,
		};
		Some(effort)
	}
}

/// A request struct sent to the API to request a message completion
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompletionRequest<'a> {
	/// The model to be used, currently `gpt-3.5-turbo`, but may change in future
	pub model: &'a str,
	/// The message history, including the message that requires completion, which should be the last one
	pub messages: Option<&'a Conversation>,
	/// The extra randomness of response
	#[serde(skip_serializing_if = "Option::is_none")]
	pub temperature: Option<f32>,
	/// The maximum number of tokens to generate in the chat completion
	pub max_completion_tokens: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	verbosity: Option<&'static str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	reasoning_effort: Option<&'a str>,
}

impl<'a> CompletionRequest<'a> {
	/// No reasoning effort set means not requesting anything from the API, which means API defaults (usually not `None` on reasoning models).
	pub fn new(
		model: &'a str,
		api_version: u32,
		reasoning_effort: Option<ReasoningEffort>,
	) -> Self {
		let is_new_api = api_version == 2;
		let is_search_api = api_version == 3;

		Self {
			model,
			messages: None,
			temperature: (!is_new_api && !is_search_api).then_some(TEMPERATURE),
			max_completion_tokens: if reasoning_effort
				.is_none_or(|effort| effort == ReasoningEffort::None)
			{
				MAX_TOKENS
			} else {
				MAX_TOKENS_REASONING
			},
			verbosity: is_new_api.then_some("low"),
			reasoning_effort: reasoning_effort.map(|e| e.as_str()),
		}
	}
	pub fn with_messages(mut self, messages: &'a Conversation) -> Self {
		self.messages = Some(messages);
		self
	}
}

/// Represents a response from the API
#[derive(Debug, Clone, PartialEq, PartialOrd, Deserialize)]
#[serde(untagged)]
pub enum ServerResponse {
	/// An error occurred, most likely the model was just overloaded
	Error {
		/// The error that happened
		error: CompletionError,
	},
	/// Completion successfuly completed
	Completion(CompletionResponse),
}

/// An error happened while requesting completion
#[derive(Debug, Clone, PartialEq, PartialOrd, Deserialize)]
pub struct CompletionError {
	/// Message, describing the error
	pub message: String,
	/// The type of error. Example: `server_error`
	#[serde(rename = "type")]
	pub error_type: String,
}

/// A response struct received from the API after requesting a message completion
#[derive(Debug, Clone, PartialEq, PartialOrd, Deserialize)]
pub struct CompletionResponse {
	/// Unique ID of the message, but not in a UUID format.
	/// Example: `chatcmpl-6p5FEv1JHictSSnDZsGU4KvbuBsbu`
	#[serde(rename = "id")]
	pub message_id: Option<String>,
	/// Unix seconds timestamp of when the response was created
	#[serde(rename = "created")]
	pub created_timestamp: Option<u64>,
	/// The model that was used for this completion
	pub model: String,
	/// Token usage of this completion
	pub usage: TokenUsage,
	/// Message choices for this response, guaranteed to contain at least one message response
	#[serde(rename = "choices")]
	pub message_choices: Vec<MessageChoice>,
}

/// A message completion choice struct
#[derive(Debug, Clone, PartialEq, PartialOrd, Deserialize)]
pub struct MessageChoice {
	/// The actual message
	pub message: ChatMessage,
	/// The reason completion was stopped
	pub finish_reason: String,
	/// The index of this message in the outer `message_choices` array
	pub index: u32,
}

/// The token usage of a specific response
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
pub struct TokenUsage {
	/// Tokens spent on the prompt message (including previous messages)
	pub prompt_tokens: u32,
	/// Tokens spent on the completion message
	pub completion_tokens: u32,
	/// Total amount of tokens used (`prompt_tokens + completion_tokens`)
	pub total_tokens: u32,
	/// "Breakdown of tokens used in a completion."
	pub completion_tokens_details: CompletionTokenDetails,
	/// "Breakdown of tokens used in the prompt."
	pub prompt_tokens_details: PromptTokenDetails,
}

impl TokenUsage {
	pub fn reasoning_ratio(&self) -> f32 {
		self.completion_tokens_details.reasoning_tokens as f32 / self.completion_tokens as f32
	}
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
pub struct PromptTokenDetails {
	/// "Cached tokens present in the prompt."
	pub cached_tokens: u32,
	/// "Audio input tokens present in the prompt."
	pub audio_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
pub struct CompletionTokenDetails {
	/// "Tokens generated by the model for reasoning."
	pub reasoning_tokens: u32,
	/// "Audio input tokens generated by the model."
	pub audio_tokens: u32,
	/// "When using Predicted Outputs, the number of tokens in the prediction that appeared in the completion."
	pub accepted_prediction_tokens: u32,
	/// "When using Predicted Outputs, the number of tokens in the prediction that did not appear in the completion. However, like reasoning tokens, these tokens are still counted in the total completion tokens for purposes of billing, output, and context window limits."
	pub rejected_prediction_tokens: u32,
}

#[extend::ext]
impl reqwest::Response {
	async fn json_and_text(self) -> (ServerResponse, String) {
		let default_encoding = "utf-8";
		let content_type = self
			.headers()
			.get(reqwest::header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse::<mime::Mime>().ok());
		let encoding_name = content_type
			.as_ref()
			.and_then(|mime| mime.get_param("charset").map(|charset| charset.as_str()))
			.unwrap_or(default_encoding);
		let encoding = encoding_rs::Encoding::for_label(encoding_name.as_bytes())
			.unwrap_or(encoding_rs::UTF_8);

		let bytes = self.bytes().await.unwrap();

		let (text, _, _) = encoding.decode(&bytes);

		let response: ServerResponse = serde_json::from_slice(&bytes).unwrap();

		(response, text.to_string())
	}
	async fn json_or_raw<T: serde::de::DeserializeOwned>(self) -> Result<T, String> {
		let status_code = self.status();
		let full = self
			.bytes()
			.await
			.map_err(|_| String::from("Problem getting response body as Bytes"))?;

		serenity::json::from_slice(&full)
			.map_err(|err| format!("Error: {err}, status code: {status_code}, response: {full:?}"))
	}
}
