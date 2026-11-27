use serenity::all::{CommandInteraction, CommandType, Context, CreateCommand, Message};
use sqlx::{Pool, Sqlite};

use crate::{
	allowances::allowance_and_max,
	conversations::store_root_message,
	error::InteractionError,
	gpt::Gpt,
	util::{flatten_message, format_chat_message, interaction_followup, interaction_reply},
};

fn take_interacted_message(interaction: &mut CommandInteraction) -> Option<Message> {
	let messages = std::mem::take(&mut interaction.data.resolved.messages);
	messages.into_values().next()
}

pub async fn handle_fact_check(
	context: Context,
	mut interaction: CommandInteraction,
	gpt: &Gpt,
	database: &Pool<Sqlite>,
) -> Result<(), ()> {
	let Some(message) = take_interacted_message(&mut interaction) else {
		eprintln!("Did not find a message for some reason.");
		let _ = interaction_reply(
			&context,
			&interaction,
			"Did not receive the message.",
			false,
		)
		.await;
		return Err(());
	};
	let text = flatten_message(&message, &context.cache);
	if text.is_empty() {
		println!("Fact check message was empty.");
		return Err(());
	}
	let input = format!("Fact check this: \"{text}\"");

	gpt.query_from_message_command(database, context, input, interaction)
		.await?;
	Ok(())
}

pub fn create_fact_check() -> CreateCommand {
	CreateCommand::new("fact check").kind(CommandType::Message)
}

pub async fn handle_translate(
	context: Context,
	mut interaction: CommandInteraction,
	gpt: &Gpt,
	database: &Pool<Sqlite>,
) -> Result<(), ()> {
	let Some(message) = take_interacted_message(&mut interaction) else {
		eprintln!("Did not find a message for some reason.");
		let _ = interaction_reply(
			&context,
			&interaction,
			"Did not receive the message.",
			false,
		)
		.await;
		return Err(());
	};
	let text = flatten_message(&message, &context.cache);
	if text.is_empty() {
		println!("Translate message was empty.");
		return Err(());
	}
	if let Err(error) = gpt
		.translate_to_english(database, &context, text, &interaction)
		.await
	{
		error.handle(&context, &interaction).await;
	}

	Ok(())
}

pub fn create_translate() -> CreateCommand {
	CreateCommand::new("translate to English").kind(CommandType::Message)
}

enum TextLanguage {
	English,
	NonEnglish,
	Mix,
}

impl Gpt {
	async fn translate_to_english(
		&self,
		database: &Pool<Sqlite>,
		context: &Context,
		input: String,
		interaction: &CommandInteraction,
	) -> Result<(), InteractionError> {
		let custom_authorization_header = self.custom_authorization_header(interaction.user.id);

		let (allowance, max_allowance) = allowance_and_max(
			database,
			interaction.user.id,
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		if allowance.is_out() {
			return Err(InteractionError::OutOfAllowance {
				allowance,
				max_allowance,
			});
		}

		interaction
			.defer(&context)
			.await
			.map_err(|err| InteractionError::Log(format!("Problem with deferring: {err}")))?;

		let query = async |system_message: &str, user_message: &str| {
			self.internal_query(
				database,
				system_message,
				user_message,
				interaction.user.id,
				custom_authorization_header,
			)
			.await
			.map_err(InteractionError::FollowUp)
		};

		let system_message = r#"Answer whether the user's text is in English, non-English or a mix of both. If the user's message is in English, reply just "English". If it is in non-English, reply just "non-English". If it's a mix of both English and non-English, reply just "Both"."#;
		let (response, mut cost) = query(system_message, &input).await?;

		let language = match response.message.content.as_str() {
			"English" => TextLanguage::English,
			"non-English" => TextLanguage::NonEnglish,
			"Both" => TextLanguage::Mix,
			other => {
				eprintln!("GPT replied with \"{other}\" instead of the expected options.");
				TextLanguage::Mix
			}
		};

		let (user_message, assistant_message) = match language {
			TextLanguage::English => {
				let (message, new_cost) = query(
					"Rephrase the user's text in plainer English. Reply only with the rephrasing.",
					&input,
				)
				.await?;
				cost += new_cost;

				(
					format!("Rephrase the following text in plainer English: \"{input}\""),
					message,
				)
			}
			TextLanguage::NonEnglish => {
				let system_message = "Translate the user's message to English. Reply only with the English translation.";
				let (message, new_cost) = query(system_message, &input).await?;
				cost += new_cost;

				(
					format!("Translate the following text to English: \"{input}\""),
					message,
				)
			}
			TextLanguage::Mix => {
				let system_message = "Isolate the non-English parts of the user's message, replying only with those non-English parts of the text.";
				let (message, new_cost) = query(system_message, &input).await?;
				let isolated_text = message.message.content;
				cost += new_cost;

				let system_message = "Translate the user's message to English. Reply only with the English translation. The user's message may consist of multiple, unconnected fragments.";
				let (message, new_cost) = query(system_message, &isolated_text).await?;
				cost += new_cost;

				(
					format!(
						"Isolate and translate only the non-English parts of the following text: \"{input}\""
					),
					message,
				)
			}
		};

		let model = self.get_user_model(database, interaction.user.id).await;
		let personality = self
			.get_user_personality(database, interaction.user.id)
			.await;

		let full_reply = format_chat_message(
			&assistant_message,
			personality.emoji(),
			cost,
			allowance,
			Some(model),
		);

		let guild_id = interaction.guild_id.unwrap();

		let own_message = interaction_followup(context, interaction, full_reply, false, false)
			.await
			.inspect_err(|err| eprintln!("Failed to follow up on interaction: {err}"))
			.map_err(|_| InteractionError::DoNothing)?;

		store_root_message(
			database,
			&own_message,
			guild_id,
			&user_message,
			&assistant_message.message.content,
			personality,
		)
		.await;

		Ok(())
	}
}
