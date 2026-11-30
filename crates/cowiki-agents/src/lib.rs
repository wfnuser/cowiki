//! Multi-agent task orchestration for CoWiki (M3): an LLM planner and two
//! editor agents that use M1 (knowledge index) and M2 (governance) as tools.
pub mod agent;
pub mod batch;
pub mod coordinator;
pub mod ledger;
pub mod llm;
pub mod plan;
pub mod schedule;
pub mod wiki;
