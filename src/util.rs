use std::fmt::Write as _;

use extend::ext;
use serenity::{
	all::{Cache, CommandInteraction, Embed, EmbedField, Message},
	builder::{
		CreateEmbed, CreateInteractionResponse, CreateInteractionResponseFollowup,
		CreateInteractionResponseMessage, CreateMessage,
	},
	constants,
	prelude::{Context, SerenityError},
};

use crate::{
	allowances::SpentAllowance,
	gpt::{GptModel, MessageChoice, ReasoningEffort},
};

#[ext]
pub impl Message {
	/// Replies to a message, without pinging, putting the text into an embed if it's too long.
	async fn reply_ext(
		&self,
		context: &Context,
		content: impl Into<String>,
	) -> Result<Message, SerenityError> {
		let content: String = content.into();
		let message_builder = CreateMessage::new().reference_message(self);
		if content.chars().count() <= constants::MESSAGE_CODE_LIMIT {
			self.channel_id
				.send_message(context, message_builder.content(content))
				.await
		} else {
			self.channel_id
				.send_message(
					context,
					message_builder.add_embed(CreateEmbed::new().description(content)),
				)
				.await
		}
	}
}

#[ext]
pub impl CommandInteraction {
	/// Replies to an interaction, putting the text into an embed if it's too long.
	async fn reply_ext(
		&self,
		context: &Context,
		content: impl Into<String>,
		ephemeral: bool,
	) -> Result<(), SerenityError> {
		let content: String = content.into();
		if content.chars().count() <= constants::MESSAGE_CODE_LIMIT {
			self.create_response(
				context,
				CreateInteractionResponse::Message(
					CreateInteractionResponseMessage::new()
						.content(content)
						.ephemeral(ephemeral),
				),
			)
			.await
		} else {
			self.create_response(
				context,
				CreateInteractionResponse::Message(
					CreateInteractionResponseMessage::new()
						.embed(CreateEmbed::new().description(content))
						.ephemeral(ephemeral),
				),
			)
			.await
		}
	}

	/// Follows up on an interaction reply (typically a defer), putting the text into an embed if it's too long.
	async fn followup_ext(
		&self,
		context: &Context,
		content: impl Into<String>,
		ephemeral: bool,
		always_embed: bool,
	) -> Result<Message, SerenityError> {
		let content: String = content.into();
		if !always_embed && content.chars().count() <= constants::MESSAGE_CODE_LIMIT {
			self.create_followup(
				&context.http,
				CreateInteractionResponseFollowup::new()
					.content(content)
					.ephemeral(ephemeral),
			)
			.await
		} else {
			self.create_followup(
				&context.http,
				CreateInteractionResponseFollowup::new()
					.embed(CreateEmbed::new().description(content))
					.ephemeral(ephemeral),
			)
			.await
		}
	}
}

const MAX_CHARS: usize = 4096;

/// Attaches formatting to the message from GPT, like "🤖 Hello. (-0.25 m$, 39.95 m$) (GPT-4)".
///
/// Also truncates the GPT output to the maximum number of `char`s allowed in a Discord embed field, if the total message ended up too long.
pub fn format_chat_message(
	response: &MessageChoice,
	emoji: &str,
	spent: SpentAllowance,
	model: &GptModel,
	reasoning_effort: ReasoningEffort,
	reasoning_ratio: f32,
) -> String {
	let mut output = response.message.content.as_str();
	let ending = ending_from_finish_reason(&response.finish_reason);
	let prefix = format!("{emoji} ");
	let mut suffix = format!(
		"\n-# {} (-{}, {}, {}",
		ending,
		spent.spent,
		spent.remaining,
		model.friendly_name()
	);
	match reasoning_effort {
		ReasoningEffort::None => suffix.push(')'),
		_ => {
			let _ = write!(
				suffix,
				", {} {:.2})",
				reasoning_effort.as_str(),
				reasoning_ratio,
			);
		}
	}

	let char_count = prefix
		.chars()
		.chain(output.chars())
		.chain(suffix.chars())
		.count();
	if let Some(excess_chars) = char_count.checked_sub(MAX_CHARS)
		&& excess_chars > 0
	{
		let end_index = response
			.message
			.content
			.char_indices()
			.nth_back(excess_chars - 1)
			.map_or(0, |(i, _)| i);

		output = &output[0..end_index];
	}

	format!("{prefix}{output}{suffix}")
}

pub fn ending_from_finish_reason(finish_reason: &str) -> &'static str {
	match finish_reason {
		// It was done.
		"stop" => "",
		// It got cut off by the token limit.
		"length" => "…",
		// Omitted content due to content filters.
		"content_filter" => " \\🙊",
		// "function call" should only happen if the AI decides to call a function, "null" means "API response still in progress or incomplete", and other options are not listed.
		reason => {
			eprintln!("GPT API somehow returned finish reason \"{reason}\".");
			"⁇"
		}
	}
}

/// Turns a message, with all of its embeds (if any) into a single string, with components separated by line break. Also replaces mentions with names.
///
/// Currently ignores components, because the current Serenity version doesn't support them. Also ignores fields that aren't *text* as such, like links.
pub fn flatten_message(message: &Message, cache: &Cache) -> String {
	itertools::Itertools::intersperse(
		[&message.content_safe(cache)]
			.into_iter()
			.chain(message.embeds.iter().flat_map(flatten_embed))
			.filter(|string| !string.is_empty())
			.map(|string| string.as_str()),
		"\n",
	)
	.collect()
}

fn flatten_embed(embed: &Embed) -> impl Iterator<Item = &String> {
	embed
		.author
		.iter()
		.map(|author| &author.name)
		.chain(&embed.title)
		.chain(&embed.description)
		.chain(embed.fields.iter().flat_map(flatten_field))
		.chain(embed.footer.as_ref().map(|footer| &footer.text))
}

fn flatten_field(field: &EmbedField) -> impl Iterator<Item = &String> {
	[&field.name, &field.value].into_iter()
}

#[cfg(test)]
mod tests {
	use crate::{allowances::Allowance, gpt::ChatMessage};

	use super::*;

	#[test]
	fn truncate() {
		let response = MessageChoice {
			message: ChatMessage::assistant(['A'; 5000].into_iter().collect::<String>()),
			finish_reason: String::from("stop"),
			index: 0,
		};
		let emoji = "🤖";
		let cost = Allowance::Nanodollars(250_000);
		let allowance = Allowance::Millidollars(20.0);

		let output = format_chat_message(
			&response,
			emoji,
			SpentAllowance {
				spent: cost,
				remaining: allowance,
			},
			&GptModel::_placeholder(),
			ReasoningEffort::None,
			0.0,
		);
		assert_eq!(output.chars().count(), MAX_CHARS);
	}
}
