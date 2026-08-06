read { path: String, offset?: Integer, limit?: Integer } — read a file at the given path. Without offset/limit — whole file. With offset — starts at line N. With limit — max N lines.
write { path: String, content: String, overwrite?: Boolean } — write content to a file. By default fails if file exists. Set overwrite: true to replace.
edit { path: String, edits: [{old_text: String, new_text: String}] } — targeted text replacements. Each old_text must be unique in the file.
delete { path: String } — delete a file.
run_command { command: String, cwd?: String } — execute a shell command. Optional cwd sets working directory.
report_to_main { kind_or_status: String, text: String } — report to the main session. For Impl: status = "solved"|"need_info"|"failed". For Conversation: kind = "new_task"|"modify_current".