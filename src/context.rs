use serenity::all::{CommandInteraction, Context, GuildId, Message, UserId};
use sqlx::{Pool, Sqlite};

use crate::{
	allowances::{CurrentAndMaxAllowance, SpentAllowance, spend_allowance},
	error::InteractionError,
	gpt::{Gpt, GptModel, ReasoningEffort, TokenUsage},
	response_styles::Personality,
	user_settings::get_reasoning_effort_setting,
};

/// References to everything the bot might need to query, prompt GPT and reply over Discord, as well as user and guild ID. Does not contain the actual message or interaction triggering the bot's response.
///
/// This also has a bunch of methods that get to be more "opinionated" than most, like filling in defaults.
///
/// As distinguished from Serenity's `Context`.
#[derive(Debug, Clone, Copy)]
pub struct ComputerContext<'l> {
	database: &'l Pool<Sqlite>,
	gpt: &'l Gpt,
	serenity_context: &'l Context,
	user_id: UserId,
	guild_id: Option<GuildId>,
}

impl<'l> ComputerContext<'l> {
	pub fn new<'i, I: IdSource>(
		context: &'l Context,
		gpt: &'l Gpt,
		database: &'l Pool<Sqlite>,
		id_source: &'i I,
	) -> Self {
		Self {
			database,
			gpt,
			serenity_context: context,
			user_id: id_source.user_id(),
			guild_id: id_source.guild_id(),
		}
	}
	pub fn database(&self) -> &'l Pool<Sqlite> {
		self.database
	}
	pub fn gpt(&self) -> &'l Gpt {
		self.gpt
	}
	pub fn serenity_context(&self) -> &'l Context {
		self.serenity_context
	}
	pub fn user_id(&self) -> UserId {
		self.user_id
	}
	pub fn guild_id(&self) -> Option<GuildId> {
		self.guild_id
	}
	pub async fn current_and_max_allowance(&self) -> CurrentAndMaxAllowance {
		CurrentAndMaxAllowance::get(
			self.database,
			self.user_id(),
			self.gpt.daily_allowance(),
			self.gpt.accrual_days(),
			self.gpt
				.custom_authorization_header(self.user_id())
				.is_some(),
		)
		.await
	}
	pub async fn spend_allowance(
		&self,
		token_usage: TokenUsage,
		model: &GptModel,
	) -> SpentAllowance {
		spend_allowance(
			self.database,
			self.user_id(),
			token_usage,
			model,
			self.gpt.daily_allowance(),
			self.gpt.accrual_days(),
			self.gpt
				.custom_authorization_header(self.user_id())
				.is_some(),
		)
		.await
	}
	pub async fn get_user_model(&self) -> &'l GptModel {
		self.gpt()
			.get_user_model(self.database(), self.user_id())
			.await
	}
	pub async fn get_user_personality(&self) -> Personality<'l> {
		self.gpt()
			.get_user_personality(self.database(), self.user_id())
			.await
	}
	pub async fn get_user_reasoning_effort(&self) -> ReasoningEffort {
		get_reasoning_effort_setting(self.database(), self.user_id())
			.await
			.unwrap_or_default()
	}
	pub async fn defer(&self, interaction: &CommandInteraction) -> Result<(), InteractionError> {
		interaction
			.defer(self.serenity_context())
			.await
			.map_err(|err| {
				eprintln!("{err:?}");
				InteractionError::Log("Failed to defer somehow".to_string())
			})
	}
}

pub trait IdSource {
	fn user_id(&self) -> UserId;
	fn guild_id(&self) -> Option<GuildId>;
}

impl IdSource for Message {
	fn user_id(&self) -> UserId {
		self.author.id
	}
	fn guild_id(&self) -> Option<GuildId> {
		self.guild_id
	}
}

impl IdSource for CommandInteraction {
	fn user_id(&self) -> UserId {
		self.user.id
	}
	fn guild_id(&self) -> Option<GuildId> {
		self.guild_id
	}
}

impl IdSource for UserId {
	fn user_id(&self) -> UserId {
		*self
	}
	fn guild_id(&self) -> Option<GuildId> {
		None
	}
}
