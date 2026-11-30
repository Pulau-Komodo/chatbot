use std::sync::Arc;

use serde::Serialize;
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
	util::{CommandInteractionExt, MessageExt as _, format_chat_message},
};

/// A conversation between a user and GPT. Always starts with a system message and user message, then zero or more pairs of an assistant message and a user message.
///
/// Ready to be serialized and sent to the API.
#[derive(Debug, Serialize, PartialEq)]
#[serde(transparent)]
pub struct Conversation {
	history: Vec<ChatMessage>,
}

impl Conversation {
	pub fn new(system_message: impl Into<String>, user_message: impl Into<String>) -> Self {
		let history = vec![
			ChatMessage::system(system_message),
			ChatMessage::user(user_message, None),
		];
		Self { history }
	}
	/// Get a history from the database, adding the specified system message to the start and the specified user message to the end.
	pub async fn get_from_database(
		database: &Pool<Sqlite>,
		parent: MessageIds,
		system_message: impl Into<String>,
		user_message: impl Into<String>,
	) -> Option<Self> {
		let (guild_id, channel_id, message_id) = parent.as_i64s();
		let stored_history = query!(
			r"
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
		.fetch_all(database)
		.await
		.unwrap();
		if stored_history.is_empty() {
			// Found no actual history, so ignore this message. This most typically happens when replying to a bot message that was not a GPT response, like an error message. But it can also just be that the message was deleted from the database.
			return None;
		}
		let history = std::iter::once(ChatMessage::system(system_message))
			.chain(stored_history.into_iter().rev().flat_map(|record| {
				[
					ChatMessage::user(record.input, None),
					ChatMessage::assistant(record.output),
				]
			}))
			.chain(std::iter::once(ChatMessage::user(user_message, None)))
			.collect();

		Some(Self { history })
	}
}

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

				let own_message = message.reply_ext(&context, full_reply).await.unwrap();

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
				interaction
					.followup_ext(&context, text, false, false)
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

				let own_message = interaction
					.followup_ext(&context, full_reply, false, false)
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
			let personality = self.get_message_personality(database, parent_id).await;
			let Some(history) = Conversation::get_from_database(
				database,
				parent_id,
				personality.system_message(),
				input,
			)
			.await
			else {
				println!("A parent message with IDs {parent_id:?} was not found in the database.");
				// Parent not found.
				return InnerQueryResult::ParentNotFound;
			};
			(history, personality)
		} else {
			let personality = self.get_user_personality(database, user_id).await;
			let history = Conversation::new(personality.system_message(), input);
			(history, personality)
		};

		let model = self.get_user_model(database, user_id).await;

		let authorization_header =
			custom_authorization_header.unwrap_or(self.authorization_header());

		let mut response = match self
			.send_with_model(&history, model, authorization_header)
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
}

pub async fn get_message_personality(
	executor: &Pool<Sqlite>,
	parent: MessageIds,
) -> Option<String> {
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
