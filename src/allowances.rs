use std::fmt::{Display, Write};
use std::ops::{Add, AddAssign};

use chrono::{DateTime, Duration, Utc};
use serenity::all::{CommandInteraction, CommandOptionType};
use serenity::builder::{CreateCommand, CreateCommandOption};
use serenity::{model::prelude::UserId, prelude::Context};
use sqlx::{Pool, Sqlite, query};

use crate::gpt::{GptModel, TokenUsage};
use crate::util::CommandInteractionExt as _;

/// The allowance a user gets over time each day, in nanodollars, by default.
pub const DEFAULT_DAILY_ALLOWANCE: u32 = 2_500_000;
/// The number of days' worth of allowance a user can save up before it stops accruing, by default.
pub const DEFAULT_ACCRUAL_DAYS: f32 = 4.0;

const MILLISECONDS_PER_DAY: u64 = 1000 * 60 * 60 * 24;

#[derive(Debug, Clone, Copy)]
/// Be aware of range issues converting millidollars (`f32`) to nanodollars (`i32`).
pub enum Allowance {
	Millidollars(f32),
	Nanodollars(i32),
	Infinite,
}

impl Allowance {
	pub fn new_max(daily_allowance: u32, accrual_days: f32) -> Self {
		Self::Millidollars(nanodollars_to_millidollars(
			daily_allowance as f32 * accrual_days,
		))
	}
	pub fn from_time_to_full(
		time_to_full: DateTime<Utc>,
		daily_allowance: u32,
		accrual_days: f32,
	) -> Self {
		let duration = time_to_full - Utc::now();
		let days_left = duration.num_milliseconds() as f32 / MILLISECONDS_PER_DAY as f32;
		let missing_allowance = days_left * daily_allowance as f32;
		Self::Nanodollars((daily_allowance as f32 * accrual_days - missing_allowance) as i32)
	}
	pub async fn check(
		executor: &Pool<Sqlite>,
		user: UserId,
		daily_allowance: u32,
		accrual_days: f32,
	) -> Self {
		let time = time_to_full(executor, user).await;
		if let Some(time) = time {
			Self::from_time_to_full(time, daily_allowance, accrual_days)
		} else {
			Self::new_max(daily_allowance, accrual_days)
		}
	}
	pub fn is_out(&self) -> bool {
		match self {
			Self::Millidollars(n) => *n <= 0.0,
			Self::Nanodollars(n) => *n <= 0,
			Self::Infinite => false,
		}
	}
}

impl Display for Allowance {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Millidollars(n) => f.write_fmt(format_args!("{n} m$")),
			Self::Nanodollars(n) => f.write_fmt(format_args!(
				"{} m$",
				nanodollars_to_millidollars(*n as f32)
			)),
			Self::Infinite => f.write_char('∞'),
		}
	}
}

impl Add for Allowance {
	type Output = Self;

	fn add(self, rhs: Self) -> Self::Output {
		match (self, rhs) {
			(Self::Nanodollars(a), Self::Nanodollars(b)) => Self::Nanodollars(a + b),
			(Self::Millidollars(a), Self::Millidollars(b)) => Self::Millidollars(a + b),
			(Self::Nanodollars(a), Self::Millidollars(b))
			| (Self::Millidollars(b), Self::Nanodollars(a)) => {
				Self::Millidollars(nanodollars_to_millidollars(a as f32) + b)
			}
			(Self::Infinite, _) | (_, Self::Infinite) => Self::Infinite,
		}
	}
}

impl AddAssign for Allowance {
	fn add_assign(&mut self, rhs: Self) {
		*self = *self + rhs;
	}
}

#[derive(Debug, Clone, Copy)]
pub struct CurrentAndMaxAllowance {
	pub current: Allowance,
	pub max: Allowance,
}

impl CurrentAndMaxAllowance {
	pub async fn get(
		database: &Pool<Sqlite>,
		user: UserId,
		daily_allowance: u32,
		accrual_days: f32,
		is_allowance_infinite: bool,
	) -> Self {
		if is_allowance_infinite {
			return Self {
				current: Allowance::Infinite,
				max: Allowance::Infinite,
			};
		}
		let current = Allowance::check(database, user, daily_allowance, accrual_days).await;
		let max = Allowance::new_max(daily_allowance, accrual_days);
		Self { current, max }
	}
	pub fn is_out(&self) -> bool {
		self.current.is_out()
	}
}

#[derive(Debug, Clone, Copy)]
pub struct SpentAllowance {
	pub spent: Allowance,
	pub remaining: Allowance,
}

async fn time_to_full(executor: &Pool<Sqlite>, user: UserId) -> Option<DateTime<Utc>> {
	let user_id = user.get() as i64;
	let result = query!(
		"
		SELECT time_to_full
		FROM allowances
		WHERE user = ?
		",
		user_id
	)
	.fetch_optional(executor)
	.await
	.unwrap();
	result
		.map(|record| DateTime::from_naive_utc_and_offset(record.time_to_full, Utc).max(Utc::now()))
}

/// Takes the specified number of tokens' worth from the user's allowance, then returns the new allowance and what the cost ended up being.
pub async fn spend_allowance(
	executor: &Pool<Sqlite>,
	user: UserId,
	token_usage: TokenUsage,
	model: &GptModel,
	daily_allowance: u32,
	accrual_days: f32,
	is_allowance_infinite: bool,
) -> SpentAllowance {
	let cost = model.get_cost(token_usage);

	let added_milliseconds = cost as u64 * MILLISECONDS_PER_DAY / daily_allowance as u64;
	let time = time_to_full(executor, user).await.unwrap_or_else(Utc::now);
	let new_time = time + Duration::milliseconds(added_milliseconds as i64);
	let user_id = user.get() as i64;

	query!(
		"
		INSERT INTO allowances (user, time_to_full)
		VALUES (?, ?)
		",
		user_id,
		new_time,
	)
	.execute(executor)
	.await
	.unwrap();

	let model = model.name();
	query!(
		"
		INSERT INTO spending (user, cost, input_tokens, output_tokens, model)
		VALUES (?, ?, ?, ?, ?)
		",
		user_id,
		cost,
		token_usage.prompt_tokens,
		token_usage.completion_tokens,
		model,
	)
	.execute(executor)
	.await
	.unwrap();

	let allowance = if is_allowance_infinite {
		Allowance::Infinite
	} else {
		Allowance::from_time_to_full(new_time, daily_allowance, accrual_days)
	};

	SpentAllowance {
		spent: Allowance::Nanodollars(cost as i32),
		remaining: allowance,
	}
}

const PRECISION_MULTIPLIER: f32 = 100.0;
const MILLIDOLLARS_PER_NANODOLLAR: f32 = 1.0e6;

/// Converts an integer number of nanodollars to a float number of millidollars, rounded to 2 decimal places.
fn nanodollars_to_millidollars(allowance: f32) -> f32 {
	let millidollars = allowance / MILLIDOLLARS_PER_NANODOLLAR;
	(millidollars * PRECISION_MULTIPLIER).round() / PRECISION_MULTIPLIER
}

pub async fn command_check(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
	daily_allowance: u32,
	accrual_days: f32,
) -> Result<(), ()> {
	let allowance =
		Allowance::check(executor, interaction.user.id, daily_allowance, accrual_days).await;
	let max_allowance = Allowance::new_max(daily_allowance, accrual_days);
	let content = format!("You have {} out of {} left.", allowance, max_allowance);
	interaction
		.reply_ext(&context, content, false)
		.await
		.unwrap();
	Ok(())
}
pub fn register() -> CreateCommand {
	CreateCommand::new("allowance").description("Check your current allowance for using GPT.")
}

async fn get_expenditure(executor: &Pool<Sqlite>, user: Option<UserId>) -> u64 {
	if let Some(user) = user {
		let user_id = user.get() as i64;
		query!(
			"
			SELECT SUM(cost) as cost
			FROM spending
			WHERE user = ?
			",
			user_id
		)
		.fetch_one(executor)
		.await
		.unwrap()
		.cost
		.map(|n| n as u64)
	} else {
		query!(
			"
			SELECT SUM(cost) as cost
			FROM spending
			",
		)
		.fetch_one(executor)
		.await
		.unwrap()
		.cost
		.map(|n| n as u64)
	}
	.unwrap_or(0)
}

pub async fn command_expenditure(
	context: Context,
	interaction: CommandInteraction,
	executor: &Pool<Sqlite>,
) -> Result<(), ()> {
	let all = interaction
		.data
		.options
		.get(0)
		.and_then(|option| option.value.as_bool())
		.unwrap_or(false);
	let expenditure = get_expenditure(executor, (!all).then_some(interaction.user.id)).await;
	let millidollars = nanodollars_to_millidollars(expenditure as f32);
	let content = if !all {
		format!("You have used {} millidollars.", millidollars)
	} else {
		format!("Everyone combined has used {} millidollars.", millidollars)
	};
	interaction
		.reply_ext(&context, content, false)
		.await
		.unwrap();
	Ok(())
}
pub fn register_check_expenditure() -> CreateCommand {
	CreateCommand::new("spent")
		.description("Check how many millidollars you have or everyone has used on GPT prompts.")
		.add_option(
			CreateCommandOption::new(
				CommandOptionType::Boolean,
				"all",
				"Get total spending from everyone",
			)
			.required(false),
		)
}
