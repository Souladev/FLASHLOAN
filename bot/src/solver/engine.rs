//! Artemis-inspired Event-Driven Engine Core
//! 
//! This module provides the generic `Collector`, `Strategy`, and `Executor` traits,
//! and the `Engine` orchestrator that wires them together using non-blocking channels.

use anyhow::Result;
use async_trait::async_trait;
use std::pin::Pin;
use tokio::sync::broadcast::{self, Sender};
use tokio::task::JoinSet;
use tokio_stream::{Stream, StreamExt};
use tracing::{error, info};

// ── Types ──────────────────────────────────────────────────────────────────

/// A stream of events emitted by a `Collector`.
pub type CollectorStream<'a, E> = Pin<Box<dyn Stream<Item = E> + Send + 'a>>;

// ── Traits ─────────────────────────────────────────────────────────────────

/// Defines a source of events.
#[async_trait]
pub trait Collector<E>: Send + Sync {
    /// Returns the core event stream for the collector.
    async fn get_event_stream(&self) -> Result<CollectorStream<'_, E>>;
}

/// Defines the core logic for evaluating opportunities.
#[async_trait]
pub trait Strategy<E, A>: Send + Sync {
    /// Sync the initial state of the strategy if needed (e.g. warming cache).
    async fn sync_state(&mut self) -> Result<()> { Ok(()) }

    /// Optional: receive a handle to the action sender to dispatch delayed actions.
    fn set_action_sender(&mut self, _sender: tokio::sync::broadcast::Sender<A>) {}

    /// Process an incoming event, yielding 0 or more actions.
    async fn process_event(&mut self, event: E) -> Vec<A>;
}

/// Responsible for executing actions returned by strategies.
#[async_trait]
pub trait Executor<A>: Send + Sync {
    /// Execute an action (e.g. bundle submission).
    async fn execute(&self, action: A) -> Result<()>;
}

// ── Engine ─────────────────────────────────────────────────────────────────

/// The main orchestrator. Wires up collectors to strategies to executors.
pub struct Engine<E, A> {
    collectors: Vec<Box<dyn Collector<E>>>,
    strategies: Vec<Box<dyn Strategy<E, A>>>,
    executors: Vec<Box<dyn Executor<A>>>,
    
    event_channel_capacity: usize,
    action_channel_capacity: usize,
}

impl<E, A> Engine<E, A>
where
    E: Send + Clone + 'static + std::fmt::Debug,
    A: Send + Clone + 'static + std::fmt::Debug,
{
    pub fn new() -> Self {
        Self {
            collectors: vec![],
            strategies: vec![],
            executors: vec![],
            event_channel_capacity: 1024,
            action_channel_capacity: 1024,
        }
    }

    pub fn with_event_channel_capacity(mut self, cap: usize) -> Self {
        self.event_channel_capacity = cap;
        self
    }

    pub fn with_action_channel_capacity(mut self, cap: usize) -> Self {
        self.action_channel_capacity = cap;
        self
    }

    pub fn add_collector(&mut self, collector: Box<dyn Collector<E>>) {
        self.collectors.push(collector);
    }

    pub fn add_strategy(&mut self, strategy: Box<dyn Strategy<E, A>>) {
        self.strategies.push(strategy);
    }

    pub fn add_executor(&mut self, executor: Box<dyn Executor<A>>) {
        self.executors.push(executor);
    }

    /// Run the engine loop.
    /// Spawns separate tokio tasks for each Collector, Strategy, and Executor.
    /// Returns a JoinSet that can be awaited to block the main thread.
    pub async fn run(self) -> Result<JoinSet<()>> {
        let (event_sender, _): (Sender<E>, _) = broadcast::channel(self.event_channel_capacity);
        let (action_sender, _): (Sender<A>, _) = broadcast::channel(self.action_channel_capacity);

        let mut set = JoinSet::new();

        // 1. Spawn Executors
        for executor in self.executors {
            let mut receiver = action_sender.subscribe();
            set.spawn(async move {
                info!("Artemis: starting executor task...");
                loop {
                    match receiver.recv().await {
                        Ok(action) => {
                            if let Err(e) = executor.execute(action).await {
                                error!("Executor failed to process action: {}", e);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            error!("Executor lagged by {} actions!", n);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            error!("Action channel closed");
                            break;
                        }
                    }
                }
            });
        }

        // 2. Spawn Strategies
        for mut strategy in self.strategies {
            let mut event_receiver = event_sender.subscribe();
            let action_sender = action_sender.clone();
            
            // Allow strategy to perform initial sync (e.g. graph generation)
            strategy.sync_state().await?;
            strategy.set_action_sender(action_sender.clone());

            set.spawn(async move {
                info!("Artemis: starting strategy task...");
                loop {
                    match event_receiver.recv().await {
                        Ok(event) => {
                            // Process event into actions
                            let actions = strategy.process_event(event).await;
                            for action in actions {
                                if let Err(e) = action_sender.send(action) {
                                    error!("Strategy failed to send action: {}", e);
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            error!("Strategy lagged by {} events!", n);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            error!("Event channel closed");
                            break;
                        }
                    }
                }
            });
        }

        // 3. Spawn Collectors
        for collector in self.collectors {
            let event_sender = event_sender.clone();
            set.spawn(async move {
                info!("Artemis: starting collector task...");
                
                let mut event_stream = match collector.get_event_stream().await {
                    Ok(stream) => stream,
                    Err(e) => {
                        error!("Collector failed to get event stream: {}", e);
                        return;
                    }
                };

                while let Some(event) = event_stream.next().await {
                    if let Err(e) = event_sender.send(event) {
                        error!("Collector failed to send event: {}", e);
                    }
                }
                
                info!("Collector stream ended.");
            });
        }

        Ok(set)
    }
}
