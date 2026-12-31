use serenity::{
	all::{CommandInteraction, CommandOptionType, UserId},
	builder::{CreateCommand, CreateCommandOption},
	prelude::Context,
};
use sqlx::{Pool, Sqlite, query};

use crate::{
	gpt::{Gpt, ReasoningEffort},
	response_styles::wrap_custom,
	util::CommandInteractionExt as _,
};

// Model

pub async fn get_model_setting(executor: &Pool<Sqlite>, user: UserId) -> Option<String> {
	let user_id = user.get() as i64;
	query!(
		"
		SELECT
			model
		FROM
			user_settings
		WHERE
			user = ?
		",
		user_id
	)
	.fetch_optional(executor)
	.await
	.unwrap()
	.and_then(|record| record.model)
}

async fn set_model(executor: &Pool<Sqlite>, user: UserId, model: Option<&str>) {
	let user_id = user.get() as i64;
	query!(
		"
		INSERT INTO
			user_settings (user, model)
		VALUES
			(?, ?)
		ON CONFLICT (user)
			DO UPDATE SET
				model = excluded.model
		",
		user_id,
		model
	)
	.execute(executor)
	.await
	.unwrap();
}

pub async fn _consume_model_setting(executor: &Pool<Sqlite>, user: UserId) -> Option<String> {
	let model_setting = get_model_setting(executor, user).await;
	if model_setting.is_some() {
		set_model(executor, user, None).await;
	}
	model_setting
}

/// Set the model to be used for responses.
pub async fn command_set_model(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
	gpt: &Gpt,
) -> Result<(), ()> {
	let current_model_name = get_model_setting(executor, interaction.user.id).await;
	let new_model_name = interaction
		.data
		.options
		.first()
		.unwrap()
		.value
		.as_str()
		.unwrap();
	let new_model = (new_model_name != "default")
		.then(|| gpt.get_model_by_name(new_model_name).ok_or(()))
		.transpose()?;
	let output = match (current_model_name, new_model) {
		(None, None) => format!(
			"Model was already set to default, currently {} ({})",
			gpt.default_model().friendly_name(),
			gpt.default_model().get_cost_description()
		),
		(Some(_), None) => {
			set_model(executor, interaction.user.id, None).await;
			format!(
				"Model set to default, currently {} ({}).",
				gpt.default_model().friendly_name(),
				gpt.default_model().get_cost_description()
			)
		}
		(Some(current), Some(new)) if current == new.name() => format!(
			"Model was already set to {} ({}).",
			new.friendly_name(),
			new.get_cost_description()
		),
		(_, Some(new)) => {
			set_model(executor, interaction.user.id, Some(new.name())).await;
			format!(
				"Model set to {} ({}).",
				new.friendly_name(),
				new.get_cost_description()
			)
		}
	};
	let _ = interaction.reply_ext(&context, output, true).await;
	Ok(())
}

pub fn register_set_model(gpt: &Gpt) -> CreateCommand {
	let mut model_option = CreateCommandOption::new(
		CommandOptionType::String,
		"model",
		"The model to use for your future prompts.",
	)
	.required(true)
	.add_string_choice(
		format!(
			"default, currently: {} 💸 ({})",
			gpt.default_model().friendly_name(),
			gpt.default_model().get_brief_cost_description()
		),
		"default",
	);
	for model in gpt.models() {
		let default_fragment = if model.is_default() { " (default)" } else { "" };
		model_option = model_option.add_string_choice(
			format!(
				"{}{default_fragment} 💸 ({})",
				model.friendly_name(),
				model.get_brief_cost_description()
			),
			model.name(),
		);
	}

	CreateCommand::new("model")
		.description("Sets the model to use for your future prompts.")
		.add_option(model_option)
}

// Reasoning effort

pub async fn get_reasoning_effort_setting(
	executor: &Pool<Sqlite>,
	user: UserId,
) -> Option<ReasoningEffort> {
	let user_id = user.get() as i64;
	let effort = query!(
		"
		SELECT reasoning_effort
		FROM user_settings
		WHERE user = ?
		",
		user_id
	)
	.fetch_optional(executor)
	.await
	.unwrap()?
	.reasoning_effort?;
	ReasoningEffort::from_str(&effort)
}

async fn set_reasoning_effort(
	executor: &Pool<Sqlite>,
	user: UserId,
	reasoning_effort: Option<ReasoningEffort>,
) {
	let user_id = user.get() as i64;
	let reasoning_effort = reasoning_effort.map(|e| e.as_str());
	query!(
		"
		INSERT INTO
			user_settings (user, reasoning_effort)
		VALUES
			(?, ?)
		ON CONFLICT (user)
			DO UPDATE SET
				reasoning_effort = excluded.reasoning_effort
		",
		user_id,
		reasoning_effort,
	)
	.execute(executor)
	.await
	.unwrap();
}

pub async fn command_set_reasoning_effort(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
) -> Result<(), ()> {
	let current_reasoning_effort = get_reasoning_effort_setting(executor, interaction.user.id)
		.await
		.unwrap_or_default();
	let new_reasoning_effort = interaction
		.data
		.options
		.first()
		.unwrap()
		.value
		.as_str()
		.unwrap();
	let new_reasoning_effort = ReasoningEffort::from_str(new_reasoning_effort).unwrap_or_default();
	let output = if current_reasoning_effort == new_reasoning_effort {
		format!(
			"Reasoning effort was already set to {}.",
			new_reasoning_effort.as_str()
		)
	} else {
		set_reasoning_effort(executor, interaction.user.id, Some(new_reasoning_effort)).await;
		format!(
			"Reasoning effort now set to {}.",
			new_reasoning_effort.as_str()
		)
	};

	let _ = interaction.reply_ext(&context, output, true).await;
	Ok(())
}

pub fn register_set_reasoning_effort() -> CreateCommand {
	CreateCommand::new("reasoning_effort")
		.description("Set the reasoning effort for your future prompts.")
		.add_option(
			CreateCommandOption::new(
				CommandOptionType::String,
				"reasoning_effort",
				"How much it should ponder before generating the reply.",
			)
			.required(true)
			.add_string_choice("none", "none")
			.add_string_choice("low", "low")
			.add_string_choice("medium", "medium")
			.add_string_choice("high", "high")
			.add_string_choice("extra high", "xhigh")
			.add_string_choice("max", "max"),
		)
}

// Personality

/// Get the chat personality set for the specified user.
pub async fn get_user_personality(executor: &Pool<Sqlite>, user: UserId) -> Option<String> {
	let user_id = user.get() as i64;
	query!(
		"
		SELECT
			system_message
		FROM
			user_settings
		WHERE
			user = ?
		",
		user_id
	)
	.fetch_optional(executor)
	.await
	.unwrap()
	.and_then(|record| record.system_message)
}

async fn set_personality(executor: &Pool<Sqlite>, user: UserId, personality: Option<&str>) {
	let user_id = user.get() as i64;
	query!(
		"
		INSERT INTO
			user_settings (user, system_message)
		VALUES
			(?, ?)
		ON CONFLICT (user)
			DO UPDATE SET
				system_message = excluded.system_message
		",
		user_id,
		personality,
	)
	.execute(executor)
	.await
	.unwrap();
}

pub async fn command_set_personality(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
) -> Result<(), ()> {
	let current_personality = get_user_personality(executor, interaction.user.id).await;
	let new_personality = interaction
		.data
		.options
		.first()
		.and_then(|option| option.value.as_str());

	if current_personality.as_deref() == new_personality {
		let _ = interaction
			.reply_ext(&context, "The personality is already set to that.", true)
			.await;
		return Ok(());
	}
	set_personality(executor, interaction.user.id, new_personality).await;
	let output = match new_personality {
		Some(name) => format!("Personality for future new conversations set to {name}."),
		None => String::from("Personality for future new conversations reset to default."),
	};
	let _ = interaction.reply_ext(&context, output, true).await;
	Ok(())
}

pub fn register_set_personality(gpt: &Gpt) -> CreateCommand {
	let mut personality_option = CreateCommandOption::new(
		CommandOptionType::String,
		"personality",
		"The personality your new conversations will use.",
	)
	.required(true);
	for personality in gpt.personalities() {
		personality_option = personality_option.add_string_choice(
			format!("{} {}", personality.name(), personality.emoji()),
			personality.name(),
		);
	}

	CreateCommand::new("personality")
		.description("Sets the personality for new conversations started by you.")
		.add_option(personality_option)
}

pub async fn command_set_custom_personality(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
	gpt: &Gpt,
) -> Result<(), ()> {
	let member = interaction.member.as_ref().ok_or(())?;
	if !gpt
		.prototyping_roles()
		.iter()
		.any(|role| member.roles.contains(role))
	{
		let _ = interaction
			.reply_ext(
				&context,
				"You do not have a role that allows you to use this command.",
				true,
			)
			.await;
		return Ok(());
	}

	let system_message = interaction
		.data
		.options
		.first()
		.and_then(|option| option.value.as_str())
		.ok_or(())?;

	set_personality(
		executor,
		interaction.user.id,
		Some(wrap_custom(system_message).as_str()),
	)
	.await;

	let _ = interaction
		.reply_ext(&context, "Custom personality set.", false)
		.await;

	Ok(())
}

pub fn register_set_custom_personality() -> CreateCommand {
	CreateCommand::new("custom_personality")
		.description(
			"Set a custom personality for new conversations started by you. This is meant for prototyping.",
		)
		.add_option(
			CreateCommandOption::new(
				CommandOptionType::String,
				"custom_system_message",
				"The system message to instruct GPT how to behave in the conversation.",
			)
			.required(true),
		)
}
