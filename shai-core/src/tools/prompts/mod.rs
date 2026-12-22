// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

pub mod commands;
pub mod discovery;

pub use commands::{
    expand_command_body, parse_command_args, user_prompts_dir, validate_command_name,
    CommandSource, SlashCommand, SlashCommandCatalog, MAX_COMMAND_FILE_BYTES, MAX_COMMAND_NAME_LEN,
    RESERVED_BUILTIN_NAMES,
};
pub use discovery::PromptInfo;
pub use discovery::{
    discover_prompts, load_active_prompts, load_active_prompts_from_disk, load_prompt_body,
    save_active_prompts, strip_frontmatter,
};
