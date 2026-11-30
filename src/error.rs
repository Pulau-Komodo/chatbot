use serenity::all::{CommandInteraction, Context};

use crate::{allowances::Allowance, util::CommandInteractionExt as _};

pub enum InteractionError {
	/// An error that should be output as an interaction reply.
	_Reply(String),
	/// An out-of-allowance error, which should be output as an interaction reply.
	OutOfAllowance {
		allowance: Allowance,
		max_allowance: Allowance,
	},
	/// An error that should be output as an interaction follow-up.
	FollowUp(String),
	/// An error that should be logged with no output.
	Log(String),
	/// An error that is so unlikely I just don't even care.
	DoNothing,
}

impl InteractionError {
	pub async fn handle(self, context: &Context, interaction: &CommandInteraction) {
		match self {
			Self::_Reply(text) => {
				let _ = interaction.reply_ext(context, text, false).await;
			}
			Self::OutOfAllowance {
				allowance,
				max_allowance,
			} => {
				let _ = interaction
					.reply_ext(
						context,
						format!(
							"You are out of allowance. ({}/{})",
							allowance, max_allowance
						),
						true,
					)
					.await;
			}
			Self::FollowUp(text) => {
				let _ = interaction.followup_ext(context, text, false, false).await;
			}
			Self::Log(text) => eprintln!("{text}"),
			Self::DoNothing => (),
		}
	}
}
