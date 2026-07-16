//! iskin_llm — LLM caller (L4 interface).
//!
//! Pure transport: DeepSeek client, prompt templates, typed-response
//! parsing, retry/timeout. Does not know why it is being called and
//! knows nothing about facts or goals.

// TODO: implement iskin_types::traits::LlmCaller over reqwest.
