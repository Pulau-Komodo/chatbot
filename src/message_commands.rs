use serenity::all::{CommandInteraction, CommandType, Context, CreateCommand, Message};
use sqlx::{Pool, Sqlite};

use crate::{
	allowances::{allowance_and_max, spend_allowance},
	conversations::store_root_message,
	gpt::{ChatMessage, Gpt},
	user_settings::get_model_setting,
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
		let _ =
			interaction_reply(context, interaction, "Did not receive the message.", false).await;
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
		let _ =
			interaction_reply(context, interaction, "Did not receive the message.", false).await;
		return Err(());
	};
	let text = flatten_message(&message, &context.cache);
	if text.is_empty() {
		println!("Translate message was empty.");
		return Err(());
	}
	gpt.translate_to_english(database, context, text, interaction)
		.await?;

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
		context: Context,
		input: String,
		interaction: CommandInteraction,
	) -> Result<(), ()> {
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
			let _ = interaction_reply(
				context,
				interaction,
				format!(
					"You are out of allowance. ({}/{})",
					allowance, max_allowance
				),
				true,
			)
			.await;
			return Err(());
		}

		interaction.defer(&context).await.map_err(|err| {
			eprintln!("Problem with deferring: {err}");
		})?;

		let authorization_header =
			custom_authorization_header.unwrap_or(self.authorization_header());

		let response = self
			.send_with_model(
				&[
					ChatMessage::system(
						"Answer the user's question in one word.".to_string(),
					),
					ChatMessage::user(format!(r#"Is the following text in English, non-English, or a mix of both? Reply just "English" if it is in English, reply just "Non-English" if it is not in English, and reply just "Both" if it's a mix. Here is the text: "{input}""#), None),
				],
				self.default_model(),
				authorization_header,
			)
			.await;

		let response = match response {
			Err(error) => {
				let _ = interaction_followup(context, interaction, error, false, false).await;
				return Err(());
			}
			Ok(response) => response,
		};
		let (_, mut cost) = spend_allowance(
			database,
			interaction.user.id,
			response.usage,
			self.default_model(),
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		let response = response
			.message_choices
			.first()
			.ok_or(())?
			.message
			.content
			.as_str();
		let language = match response {
			"English" | "English." => TextLanguage::English,
			"Non-English" | "Non-English." | "non-English" => TextLanguage::NonEnglish,
			"Both" | "Both." | "both" => TextLanguage::Mix,
			other => {
				println!("GPT replied with \"{other}\" instead of \"Yes\" or \"No\".");
				TextLanguage::Mix
			}
		};

		let (history, personality) = match language {
			TextLanguage::English => {
				self.start_conversation(
					database,
					interaction.user.id,
					&format!("Rephrase the following text in plainer English: \"{input}\""),
				)
				.await
			}
			TextLanguage::NonEnglish => {
				self.start_conversation(
					database,
					interaction.user.id,
					&format!("Translate the following text to English: \"{input}\""),
				)
				.await
			}
			TextLanguage::Mix => {
				let system_message = ChatMessage::system("Isolate the parts of the text requested, replying only with those parts of the text.".to_string());
				let user_message = ChatMessage::user(
					format!("Isolate the non-English parts of the following text: \"{input}\""),
					None,
				);
				let response = self
					.send_with_model(
						&[system_message, user_message],
						self.default_model(),
						authorization_header,
					)
					.await;

				let response = match response {
					Err(error) => {
						let _ =
							interaction_followup(context, interaction, error, false, false).await;
						return Err(());
					}
					Ok(response) => response,
				};

				let text = &response.message_choices.first().ok_or(())?.message.content;

				let (_, new_cost) = spend_allowance(
					database,
					interaction.user.id,
					response.usage,
					self.default_model(),
					self.daily_allowance(),
					self.accrual_days(),
					custom_authorization_header.is_some(),
				)
				.await;
				cost += new_cost;

				self.start_conversation(
					database,
					interaction.user.id,
					&format!("Translate the following text to English: \"{text}\""),
				)
				.await
			}
		};

		let model = get_model_setting(database, interaction.user.id)
			.await
			.and_then(|name| {
				let model = self.get_model_by_name(&name);
				if model.is_none() {
					println!("Warning: could not get model by name of {name}.");
				}
				model
			})
			.unwrap_or(self.default_model());

		let response = self
			.send_with_model(&history, model, authorization_header)
			.await;

		let mut response = match response {
			Err(error) => {
				let _ = interaction_followup(context, interaction, error, false, false).await;
				return Err(());
			}
			Ok(response) => response,
		};

		let (allowance, new_cost) = spend_allowance(
			database,
			interaction.user.id,
			response.usage,
			model,
			self.daily_allowance(),
			self.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		cost += new_cost;

		let full_reply = format_chat_message(
			&response.message_choices[0],
			personality.emoji(),
			cost,
			allowance,
			Some(model),
		);
		let output = std::mem::take(&mut response.message_choices[0].message.content);

		let guild_id = interaction.guild_id.unwrap();

		let own_message = interaction_followup(context, interaction, full_reply, false, false)
			.await
			.inspect_err(|err| eprintln!("Failed to follow up on interaction: {err}"))
			.map_err(|_| ())?;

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
