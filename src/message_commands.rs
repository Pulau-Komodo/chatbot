use std::collections::HashMap;

use serde::Deserialize;
use serenity::all::{CommandInteraction, CommandType, Context, CreateCommand};
use sqlx::{Pool, Sqlite};

use crate::{
	allowances::{Allowance, allowance_and_max, spend_allowance},
	conversations::{Conversation, store_root_message},
	error::InteractionError,
	gpt::{Gpt, MessageChoice},
	user_settings::get_reasoning_effort_setting,
	util::{CommandInteractionExt as _, flatten_message, format_chat_message},
};

#[derive(Debug, Clone, Copy)]
pub struct CommandContext<'l> {
	serenity_context: &'l Context,
	interaction: &'l CommandInteraction,
	gpt: &'l Gpt,
	database: &'l Pool<Sqlite>,
}

impl<'l> CommandContext<'l> {
	pub fn new(
		serenity_context: &'l Context,
		interaction: &'l CommandInteraction,
		gpt: &'l Gpt,
		database: &'l Pool<Sqlite>,
	) -> Self {
		Self {
			serenity_context,
			interaction,
			gpt,
			database,
		}
	}
}

#[derive(Debug, Deserialize)]
struct MessageCommandRaw {
	name: String,
	entry_point: String,
	#[serde(flatten)]
	handling: HashMap<String, HandlingStage>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(try_from = "MessageCommandRaw")]
pub struct MessageCommand {
	name: String,
	entry_point: String,
	#[serde(flatten)]
	handling: HashMap<String, HandlingStage>,
}

impl MessageCommand {
	pub fn create(&self) -> CreateCommand {
		CreateCommand::new(&self.name).kind(CommandType::Message)
	}
	pub fn name(&self) -> &String {
		&self.name
	}
	pub async fn handle(&self, context: CommandContext<'_>) -> Result<(), ()> {
		if let Err(error) = self.handle_internal(context).await {
			error
				.handle(context.serenity_context, context.interaction)
				.await;
		}
		Ok(())
	}
	async fn handle_internal(&self, context: CommandContext<'_>) -> Result<(), InteractionError> {
		let Some((_, message)) = context.interaction.data.resolved.messages.iter().next() else {
			eprintln!("Did not find a message for some reason.");
			return Err(InteractionError::Reply(
				"Something went wrong retrieving the message.".to_string(),
			));
		};
		let text = flatten_message(message, &context.serenity_context.cache);
		if text.is_empty() {
			println!("Translate message was empty.");
			return Err(InteractionError::DoNothing);
		}

		let user_id = context.interaction.user.id;
		let custom_authorization_header = context.gpt.custom_authorization_header(user_id);

		let (allowance, max_allowance) = allowance_and_max(
			context.database,
			user_id,
			context.gpt.daily_allowance(),
			context.gpt.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		if allowance.is_out() {
			return Err(InteractionError::OutOfAllowance {
				allowance,
				max_allowance,
			});
		}

		context
			.interaction
			.defer(context.serenity_context)
			.await
			.map_err(|err| {
				eprintln!("{err:?}");
				InteractionError::Log("Failed to defer somehow".to_string())
			})?;

		let user_model = context.gpt.get_user_model(context.database, user_id).await;
		let reasoning_effort = get_reasoning_effort_setting(context.database, user_id)
			.await
			.unwrap_or_default();

		let get_stage = |name: &str| {
			self.handling
				.iter()
				.find_map(|(stage_name, stage)| (stage_name == name).then_some(stage))
				.unwrap()
		};

		let mut cost = Allowance::Nanodollars(0);
		let mut query_short = async |system_message: &str, user_message: &str| {
			let (message, new_cost) = context
				.gpt
				.internal_query(
					context.database,
					system_message,
					user_message,
					context.interaction.user.id,
					custom_authorization_header,
				)
				.await
				.map_err(InteractionError::FollowUp)?;
			cost += new_cost;
			Ok(message)
		};

		let mut stage_id = &self.entry_point;
		let mut last_response: Option<MessageChoice> = None;

		let (query, input, retcon) = loop {
			let stage = get_stage(stage_id);
			let input = last_response
				.as_ref()
				.map(|response| &response.message.content)
				.unwrap_or(&text);

			match stage {
				HandlingStage::Decide { question, answers } => {
					let response = query_short(question, input).await?;
					let next_stage = answers
						.iter()
						.find_map(|answer| answer.next_stage_if_match(&response.message.content))
						.unwrap_or(&answers[0].next_stage);

					stage_id = next_stage;
				}
				HandlingStage::Query { query, next_stage } => {
					let response = query_short(query, input).await?;
					last_response = Some(response);

					stage_id = next_stage;
				}
				HandlingStage::Finish { query, retcon } => {
					let retcon = retcon.replace("{input}", input);
					break (query, input, retcon);
				}
			}
		};

		let (mut response, actual_reasoning) = context
			.gpt
			.send_with_model(
				&Conversation::new(query, input),
				user_model,
				reasoning_effort,
				custom_authorization_header,
			)
			.await
			.map_err(InteractionError::FollowUp)?;

		let (allowance, new_cost) = spend_allowance(
			context.database,
			context.interaction.user.id,
			response.usage,
			user_model,
			context.gpt.daily_allowance(),
			context.gpt.accrual_days(),
			custom_authorization_header.is_some(),
		)
		.await;
		cost += new_cost;

		let reasoning_ratio = response.usage.reasoning_ratio();
		let response = response.message_choices.swap_remove(0);

		let personality = context
			.gpt
			.get_user_personality(context.database, context.interaction.user.id)
			.await;

		let full_reply = format_chat_message(
			&response,
			personality.emoji(),
			cost,
			allowance,
			user_model,
			actual_reasoning,
			reasoning_ratio,
		);

		let guild_id = context.interaction.guild_id.unwrap();

		let own_message = context
			.interaction
			.followup_ext(context.serenity_context, full_reply, false, false)
			.await
			.inspect_err(|err| eprintln!("Failed to follow up on interaction: {err}"))
			.map_err(|_| InteractionError::DoNothing)?;

		store_root_message(
			context.database,
			&own_message,
			guild_id,
			&retcon,
			&response.message.content,
			personality,
		)
		.await;

		Ok(())
	}
}

impl TryFrom<MessageCommandRaw> for MessageCommand {
	type Error = String;

	fn try_from(raw: MessageCommandRaw) -> Result<Self, Self::Error> {
		enum VisitState {
			Visiting,
			Finished,
			Unvisited,
		}

		let mut states = raw
			.handling
			.keys()
			.map(|key| (key, VisitState::Unvisited))
			.collect::<HashMap<_, _>>();
		fn get<'l>(
			states: &'l HashMap<&'l String, VisitState>,
			id: &'l String,
		) -> Result<&'l VisitState, String> {
			states
				.get(id)
				.ok_or_else(|| format!("Did not find stage by id \"{id}\""))
		}
		fn set(
			states: &mut HashMap<&String, VisitState>,
			id: &String,
			state: VisitState,
		) -> Result<(), String> {
			*states
				.get_mut(id)
				.ok_or_else(|| format!("Did not find stage by id \"{id}\""))? = state;
			Ok(())
		}

		set(&mut states, &raw.entry_point, VisitState::Visiting)?;

		let mut stack = vec![(&raw.entry_point, 0)];

		while let Some((id, child_index)) = stack.last_mut() {
			let children = match raw.handling.get(*id).unwrap() {
				HandlingStage::Decide { answers, .. } => answers
					.iter()
					.map(|answer| &answer.next_stage)
					.collect::<Vec<_>>(),
				HandlingStage::Query { next_stage, .. } => vec![next_stage],
				HandlingStage::Finish { .. } => Vec::new(),
			};
			if *child_index == children.len() {
				let id = *id;
				stack.pop();
				set(&mut states, id, VisitState::Finished)?;
				continue;
			}

			let child = children[*child_index];
			*child_index += 1;

			match get(&states, child)? {
				VisitState::Visiting => {
					return Err(format!("Cycle detected at id \"{child}\""));
				}
				VisitState::Finished => continue,
				VisitState::Unvisited => {
					set(&mut states, child, VisitState::Visiting)?;
					stack.push((child, 0));
				}
			}
		}

		let unvisited = states
			.iter()
			.filter(|(_, state)| matches!(state, VisitState::Unvisited))
			.count();
		if unvisited > 0 {
			println!("Unvisited states for {}: {unvisited}", raw.name);
		}

		Ok(MessageCommand {
			name: raw.name,
			entry_point: raw.entry_point,
			handling: raw.handling,
		})
	}
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HandlingStage {
	Decide {
		question: String,
		answers: Vec<Answer>,
	},
	Query {
		query: String,
		next_stage: String,
	},
	Finish {
		query: String,
		retcon: String,
	},
}

#[derive(Debug, Deserialize, Clone)]
struct Answer {
	patterns: Vec<String>,
	next_stage: String,
}

impl Answer {
	fn next_stage_if_match(&self, answer: &str) -> Option<&String> {
		self.patterns
			.iter()
			.any(|pattern| pattern == answer)
			.then_some(&self.next_stage)
	}
}
