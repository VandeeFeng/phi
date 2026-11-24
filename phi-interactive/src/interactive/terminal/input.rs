use std::{io, time::Duration};

use crossterm::event::Event;
use futures_util::{Stream, StreamExt};
use phi_tui::{KeyInput, RuntimeEvent};

pub(in crate::interactive) async fn next_terminal_event(
    events: &mut (impl Stream<Item = io::Result<Event>> + Unpin),
    timeout: Duration,
) -> anyhow::Result<RuntimeEvent> {
    let next = async {
        loop {
            let event = events
                .next()
                .await
                .ok_or_else(|| anyhow::anyhow!("terminal input stopped unexpectedly"))??;
            let key = KeyInput::from(event);
            if key != KeyInput::None {
                return Ok(RuntimeEvent::from_key_input(key));
            }
        }
    };
    match tokio::time::timeout(timeout, next).await {
        Ok(result) => result,
        Err(_) => Ok(RuntimeEvent::Idle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use futures_util::stream;

    fn character(character: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn waiting_for_input_keeps_async_work_running() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut events = Box::pin(stream::once(async move {
            receiver.await.map_err(io::Error::other)
        }));
        let completed = tokio::spawn(async move {
            tokio::task::yield_now().await;
            sender.send(character('x')).unwrap();
        });

        assert_eq!(
            next_terminal_event(&mut events, Duration::from_secs(2))
                .await
                .unwrap(),
            RuntimeEvent::Key(KeyInput::Char('x'))
        );
        completed.await.unwrap();
    }

    #[tokio::test]
    async fn deadlines_preserve_pending_input_and_zero_wait_reads_ready_events() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let mut events = stream::poll_fn(|context| receiver.poll_recv(context));
        assert_eq!(
            next_terminal_event(&mut events, Duration::ZERO)
                .await
                .unwrap(),
            RuntimeEvent::Idle
        );
        sender.send(Ok(character('x'))).await.unwrap();
        assert_eq!(
            next_terminal_event(&mut events, Duration::ZERO)
                .await
                .unwrap(),
            RuntimeEvent::Key(KeyInput::Char('x'))
        );
    }

    #[tokio::test]
    async fn events_keep_order_skip_key_releases_and_report_source_failures() {
        let mut events = stream::iter([
            Ok(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ))),
            Ok(Event::Resize(80, 24)),
            Ok(Event::FocusGained),
            Ok(Event::Paste("draft\r\ntext".into())),
            Ok(character('a')),
            Err(io::Error::other("input failure")),
        ]);
        for expected in [
            RuntimeEvent::Resize,
            RuntimeEvent::TerminalFocus(true),
            RuntimeEvent::Key(KeyInput::Paste("draft\r\ntext".into())),
            RuntimeEvent::Key(KeyInput::Char('a')),
        ] {
            assert_eq!(
                next_terminal_event(&mut events, Duration::ZERO)
                    .await
                    .unwrap(),
                expected
            );
        }
        assert_eq!(
            next_terminal_event(&mut events, Duration::ZERO)
                .await
                .unwrap_err()
                .to_string(),
            "input failure"
        );
        assert_eq!(
            next_terminal_event(&mut events, Duration::ZERO)
                .await
                .unwrap_err()
                .to_string(),
            "terminal input stopped unexpectedly"
        );
    }
}
