use serde::Deserialize;
use serenity::{
	all::{CommandInteraction, CommandOptionType},
	builder::{CreateCommand, CreateCommandOption},
	client::Context,
};
use sqlx::{Pool, Sqlite};

use crate::{
	context::ComputerContext,
	conversations::Conversation,
	gpt::Gpt,
	util::{CommandInteractionExt as _, format_chat_message},
};

#[derive(Debug, Clone, Deserialize)]
pub struct OneOffCommand {
	name: String,
	emoji: String,
	description: String,
	argument: String,
	argument_description: String,
	system_message: String,
	model_override: Option<String>,
}

impl OneOffCommand {
	pub fn name(&self) -> &str {
		&self.name
	}
	pub fn create(&self) -> CreateCommand {
		CreateCommand::new(&self.name)
			.description(&self.description)
			.add_option(
				CreateCommandOption::new(
					CommandOptionType::String,
					&self.argument,
					&self.argument_description,
				)
				.required(true),
			)
	}
	pub async fn handle(
		&self,
		context: Context,
		interaction: CommandInteraction,
		gpt: &Gpt,
		database: &Pool<Sqlite>,
	) -> Result<(), ()> {
		let context = ComputerContext::new(&context, gpt, database, &interaction);
		single_text_input_with_system_message(
			context,
			&interaction,
			&self.emoji,
			&self.system_message,
			self.model_override.as_deref(),
		)
		.await
	}
}

impl Gpt {
	/// An OK result is a success response from the GPT API. An error can be an error response from the API or an error before even sending to the API.
	async fn one_off(
		&self,
		context: ComputerContext<'_>,
		system_message: &str,
		emoji: &str,
		input: &str,
		model_override: Option<&str>,
	) -> Result<String, String> {
		let custom_authorization_header = self.custom_authorization_header(context.user_id());

		let allowance = context.current_and_max_allowance().await;
		if allowance.current.is_out() {
			return Err(format!(
				"You are out of allowance. ({}/{})",
				allowance.current, allowance.max
			));
		}

		let model = match model_override {
			Some(name) => self
				.get_model_by_name(name)
				.expect("The model override model was not present"),
			None => context.get_user_model().await,
		};
		let reasoning = context.get_user_reasoning_effort().await;

		let (response, actual_reasoning) = self
			.send_with_model(
				&Conversation::new(system_message, input),
				model,
				reasoning,
				custom_authorization_header,
			)
			.await?;

		let spent = context.spend_allowance(response.usage, model).await;

		Ok(format_chat_message(
			&response.message_choices[0],
			emoji,
			spent,
			model,
			actual_reasoning,
			response.usage.reasoning_ratio(),
		))
	}
}

async fn single_text_input_with_system_message(
	context: ComputerContext<'_>,
	interaction: &CommandInteraction,
	emoji: &str,
	system_message: &str,
	model_override: Option<&str>,
) -> Result<(), ()> {
	let Some(input) = interaction
		.data
		.options
		.first()
		.and_then(|option| option.value.as_str())
	else {
		return Err(());
	};

	context.defer(interaction).await.map_err(|_| ())?;

	let response = match context
		.gpt()
		.one_off(context, system_message, emoji, input, model_override)
		.await
	{
		Ok(response) => response,
		Err(error) => {
			let _ = interaction
				.followup_ext(context.serenity_context(), error, true, false)
				.await;
			return Ok(());
		}
	};
	let _ = interaction
		.followup_ext(context.serenity_context(), response, false, true)
		.await;
	Ok(())
}
