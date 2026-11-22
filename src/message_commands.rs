use serenity::all::{CommandInteraction, CommandType, Context, CreateCommand, Message};
use sqlx::{Pool, Sqlite};

use crate::{gpt::Gpt, util::interaction_reply};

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
	let Some(mut message) = take_interacted_message(&mut interaction) else {
		eprintln!("Did not find a message for some reason.");
		let _ =
			interaction_reply(context, interaction, "Did not receive the message.", false).await;
		return Err(());
	};
	let text = std::mem::take(&mut message.content);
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
