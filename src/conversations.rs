use std::sync::Arc;

use serenity::{
	all::{Cache, ChannelId, CommandInteraction, GuildId, UserId},
	model::prelude::{Message, MessageId},
	prelude::Context,
};
use sqlx::{Pool, Sqlite, query};

use crate::{
	allowances::{allowance_and_max, spend_allowance},
	gpt::{ChatMessage, Gpt},
	response_styles::Personality,
	user_settings::{get_model_setting, get_user_personality},
	util::{format_chat_message, interaction_followup, reply},
};

enum InnerQueryResult<'l> {
	Success {
		/// The full message that should be output to the user.
		full_reply: String,
		/// The GPT output to be logged.
		output: String,
		/// The personality that was used.
		personality: Personality<'l>,
	},
	/// An error message to output to the user.
	Error(String),
	/// Parent was expected but not found in the database so just do nothing.
	ParentNotFound,
}

impl Gpt {
	/// Start or continue a conversation, based on the presence of `parent`.
	pub async fn query(
		&self,
		database: &Pool<Sqlite>,
		context: Context,
		input: String,
		message: Message,
		parent: Option<MessageIds>,
	) {
		match self
			.query_inner(database, &input, message.author.id, parent)
			.await
		{
			InnerQueryResult::Error(text) => {
				message.reply(&context.http, text).await.unwrap();
			}
			InnerQueryResult::ParentNotFound => (),
			InnerQueryResult::Success {
				full_reply,
				output,
				personality,
			} => {
				let guild_id = message.guild_id.unwrap();

				let own_message = reply(message, &context.http, full_reply).await.unwrap();

				if let Some(parent) = parent {
					store_child_message(
						database,
						&own_message,
						guild_id,
						parent,
						&input,
						&output,
						personality,
					)
					.await;
				} else {
					store_root_message(
						database,
						&own_message,
						guild_id,
						&input,
						&output,
						personality,
					)
					.await;
				}
			}
		}
	}

	/// Start a conversation triggered by a message command.
	pub async fn query_from_message_command(
		&self,
		database: &Pool<Sqlite>,
		context: Context,
		input: String,
		interaction: CommandInteraction,
	) -> Result<(), ()> {
		interaction.defer(&context).await.map_err(|err| {
			eprintln!("Problem with deferring: {err}");
		})?;

		match self
			.query_inner(database, &input, interaction.user.id, None)
			.await
		{
			InnerQueryResult::Error(text) => {
				eprintln!("Problem with message command: {text}");
				interaction_followup(context, interaction, text, false, false)
					.await
					.map(|_| ())
					.map_err(|_| ())
			}
			InnerQueryResult::ParentNotFound => {
				eprintln!("Ran into \"parent not found\" on message command");
				let _ = interaction.delete_response(&context.http).await;
				Err(())
			}
			InnerQueryResult::Success {
				full_reply,
				output,
				personality,
			} => {
				let guild_id = interaction.guild_id.unwrap();

				let own_message =
					interaction_followup(context, interaction, full_reply, false, false)
						.await
						.inspect_err(|err| eprintln!("Failed to follow up on interaction: {err}"))
						.unwrap();

				store_root_message(
					database,
					&own_message,
					guild_id,
					&input,
					&output,
					personality,
				)
				.await;

				Ok(())
			}
		}
	}

	async fn query_inner(
		&'_ self,
		database: &Pool<Sqlite>,
		input: &str,
		user_id: UserId,
		parent: Option<MessageIds>,
	) -> InnerQueryResult<'_> {
		let custom_authorization_header = self.custom_authorization_header(user_id);

		let (allowance, max_allowance) = allowance_and_max(
			database,
			user_id,
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		if allowance.is_out() {
			return InnerQueryResult::Error(format!(
				"You are out of allowance. ({}/{})",
				allowance, max_allowance
			));
		}

		let (history, personality) = if let Some(parent_id) = parent {
			let Some(values) = self.continue_conversation(database, parent_id, input).await else {
				println!("A parent message with IDs {parent_id:?} was not found in the database.");
				// Parent not found.
				return InnerQueryResult::ParentNotFound;
			};
			values
		} else {
			self.start_conversation(database, user_id, input).await
		};

		let model = get_model_setting(database, user_id)
			.await
			.and_then(|name| {
				let model = self.get_model_by_name(&name);
				if model.is_none() {
					println!("Warning: could not get model by name of {name}.");
				}
				model
			})
			.unwrap_or(self.default_model());

		let authorization_header =
			custom_authorization_header.unwrap_or(self.authorization_header());

		let mut response = match self
			.send(
				&history,
				model.name(),
				model.api_version(),
				model.reasoning_effort(),
				authorization_header,
			)
			.await
		{
			Ok(response) => response,
			Err(error_message) => {
				return InnerQueryResult::Error(error_message);
			}
		};

		let (allowance, cost) = spend_allowance(
			database,
			user_id,
			response.usage,
			model,
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;

		let full_reply = format_chat_message(
			&response.message_choices[0],
			personality.emoji(),
			cost,
			allowance,
			Some(model),
		);
		let output = std::mem::take(&mut response.message_choices[0].message.content);

		InnerQueryResult::Success {
			full_reply,
			output,
			personality,
		}
	}

	/// Start a new conversation, creating the appropriate history, but not sending anything to GPT or to the database yet.
	pub async fn start_conversation(
		&'_ self,
		executor: &Pool<Sqlite>,
		user_id: UserId,
		input: &str,
	) -> (Vec<ChatMessage>, Personality<'_>) {
		let personality = get_user_personality(executor, user_id)
			.await
			.and_then(|name| self.get_personality_by_name(&name))
			.unwrap_or(Personality::Preset(self.default_personality()));
		let history = [
			ChatMessage::system(personality.system_message().to_string()),
			ChatMessage::user(input.to_string(), None),
		]
		.to_vec();
		(history, personality)
	}

	/// Attempt to continue an existing conversation from a reply.
	async fn continue_conversation(
		&'_ self,
		executor: &Pool<Sqlite>,
		parent: MessageIds,
		input: &str,
	) -> Option<(Vec<ChatMessage>, Personality<'_>)> {
		let personality = get_message_personality(executor, parent)
			.await
			.and_then(|per| self.get_personality_by_name(&per))
			.unwrap_or(Personality::Preset(self.default_personality()));
		let mut history =
			get_history_from_database(executor, parent, personality.system_message().to_string())
				.await;
		if history.len() == 1 {
			// Found no actual history, so ignore this message. This most typically happens when replying to a bot message that was not a GPT response, like an error message.
			return None;
		}
		history.push(ChatMessage::user(input.to_string(), None));
		Some((history, personality))
	}
}

async fn get_history_from_database(
	executor: &Pool<Sqlite>,
	parent: MessageIds,
	system_message: String,
) -> Vec<ChatMessage> {
	let (guild_id, channel_id, message_id) = parent.as_i64s();
	let stored_history = query!(
		"
		WITH RECURSIVE chain (
			next,
			input_n,
			output_n
		)
		AS (
			SELECT parent,
				input,
				output
			FROM conversations
			WHERE message = ? AND channel = ? AND guild = ?
			UNION ALL
			SELECT parent,
				input,
				output
			FROM chain,
				conversations
			WHERE message = next
			LIMIT 20
		)
		SELECT input_n AS input,
			output_n AS output
		FROM chain;
		",
		message_id,
		channel_id,
		guild_id
	)
	.fetch_all(executor)
	.await
	.unwrap();
	std::iter::once(ChatMessage::system(system_message))
		.chain(stored_history.into_iter().rev().flat_map(|record| {
			[
				ChatMessage::user(record.input, None),
				ChatMessage::assistant(record.output),
			]
		}))
		.collect()
}

async fn get_message_personality(executor: &Pool<Sqlite>, parent: MessageIds) -> Option<String> {
	let (guild_id, channel_id, message_id) = parent.as_i64s();
	query!(
		"
		SELECT
			system_message
		FROM
			conversations
		WHERE
			message = ? AND channel = ? AND guild = ?
		",
		message_id,
		channel_id,
		guild_id,
	)
	.fetch_optional(executor)
	.await
	.unwrap()
	.and_then(|record| record.system_message)
}

pub async fn store_root_message(
	executor: &Pool<Sqlite>,
	message: &Message,
	guild_id: GuildId,
	input: &str,
	output: &str,
	personality: Personality<'_>,
) {
	let message_id = message.id.get() as i64;
	let channel_id = message.channel_id.get() as i64;
	let guild_id = guild_id.get() as i64;
	let system_message = personality.database_name();
	query!(
		"
		INSERT INTO
			conversations (message, channel, guild, input, output, system_message)
		VALUES
			(?, ?, ?, ?, ?, ?)
		",
		message_id,
		channel_id,
		guild_id,
		input,
		output,
		system_message,
	)
	.execute(executor)
	.await
	.unwrap();
}

async fn store_child_message(
	executor: &Pool<Sqlite>,
	message: &Message,
	guild_id: GuildId,
	parent: MessageIds,
	input: &str,
	output: &str,
	personality: Personality<'_>,
) {
	let message_id = message.id.get() as i64;
	let channel_id = message.channel_id.get() as i64;
	let guild_id = guild_id.get() as i64;
	let parent_id = parent.message_id.get() as i64;
	let system_message = personality.database_name();
	query!(
		"
		INSERT INTO
			conversations (message, channel, guild, parent, input, output, system_message)
		VALUES
			(?, ?, ?, ?, ?, ?, ?)
		",
		message_id,
		channel_id,
		guild_id,
		parent_id,
		input,
		output,
		system_message,
	)
	.execute(executor)
	.await
	.unwrap();
}

#[derive(Debug, Clone, Copy)]
pub struct MessageIds {
	pub guild_id: GuildId,
	pub channel_id: ChannelId,
	pub message_id: MessageId,
}

impl MessageIds {
	pub fn new(guild_id: GuildId, channel_id: ChannelId, message_id: MessageId) -> Self {
		Self {
			guild_id,
			channel_id,
			message_id,
		}
	}
	/// Whether the message is allowed to reply to this message in this context. A message is allowed reply to a message when the guild of that message is the same as where the reply is, and the replying user has access to view the channel.
	pub fn is_allowed_to_be_replied_to(&self, message: &Message, cache: &Arc<Cache>) -> bool {
		if self.guild_id != message.guild_id.unwrap() {
			// Cross-guild replying is not allowed.
			false
		} else if self.channel_id == message.channel_id {
			// Same channel is always allowed.
			true
		} else {
			let Some(guild) = cache.guild(self.guild_id) else {
				return false;
			};
			let Some(channel) = guild.channels.get(&self.channel_id) else {
				return false;
			};
			guild
				.partial_member_permissions_in(
					channel,
					message.author.id,
					message.member.as_ref().unwrap(),
				)
				.view_channel()
		}
	}
	/// This is how they are stored in the database, out of necessity. Returns guild ID, channel ID and message ID, in that order.
	pub fn as_i64s(self) -> (i64, i64, i64) {
		(
			self.guild_id.get() as i64,
			self.channel_id.get() as i64,
			self.message_id.get() as i64,
		)
	}
}
