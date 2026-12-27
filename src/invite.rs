use matrix_sdk::{Error, Room, RoomMemberships};
use std::{fmt::Debug, future::Future, time::Duration};
use tracing::{error, info, warn};

pub(super) trait InviteRoom {
    type Error: Debug;

    fn id(&self) -> &str;
    async fn join(&self) -> Result<(), Self::Error>;
    async fn active_member_count(&self) -> Result<usize, Self::Error>;
    async fn leave(&self) -> Result<(), Self::Error>;
}

impl InviteRoom for Room {
    type Error = Error;

    fn id(&self) -> &str {
        self.room_id().as_str()
    }

    async fn join(&self) -> Result<(), Error> {
        Room::join(self).await
    }

    async fn active_member_count(&self) -> Result<usize, Error> {
        self.members(RoomMemberships::ACTIVE)
            .await
            .map(|members| members.len())
    }

    async fn leave(&self) -> Result<(), Error> {
        Room::leave(self).await
    }
}

pub(super) async fn join_invited_room<R, F, Fut, Wait>(
    room: R,
    room_size_limit: Option<usize>,
    callback: Option<F>,
    mut sleep: impl FnMut(Duration) -> Wait,
) where
    R: InviteRoom,
    F: FnOnce(R) -> Fut,
    Fut: Future<Output = Result<(), ()>>,
    Wait: Future<Output = ()>,
{
    info!("Autojoining room {}", room.id());
    let mut delay = 2;

    while let Err(err) = room.join().await {
        warn!(
            "Failed to join room {} ({err:?}), retrying in {delay}s",
            room.id()
        );

        sleep(Duration::from_secs(delay)).await;
        delay *= 2;

        if delay > 3600 {
            error!("Can't join room {} ({err:?})", room.id());
            return;
        }
    }

    if let Some(limit) = room_size_limit {
        if room
            .active_member_count()
            .await
            .is_ok_and(|count| count > limit)
        {
            warn!("Room {} has too many members, refusing to join", room.id());
            if let Err(e) = room.leave().await {
                error!("Error leaving room: {:?}", e);
            }
            return;
        }
    }
    info!("Successfully joined room {}", room.id());
    if let Some(callback) = callback {
        if let Err(e) = callback(room).await {
            error!("Error joining room: {:?}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        future::ready,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Effect {
        Join,
        Sleep(u64),
        SizeLookup,
        Leave,
        Callback,
    }

    struct ScriptedRoom<'a> {
        failures_left: Cell<usize>,
        member_count: Result<usize, ()>,
        effects: &'a RefCell<Vec<Effect>>,
    }

    impl InviteRoom for ScriptedRoom<'_> {
        type Error = ();

        fn id(&self) -> &str {
            "!fake:example.invalid"
        }

        async fn join(&self) -> Result<(), ()> {
            self.effects.borrow_mut().push(Effect::Join);
            if self.failures_left.get() == 0 {
                Ok(())
            } else {
                self.failures_left.set(self.failures_left.get() - 1);
                Err(())
            }
        }

        async fn active_member_count(&self) -> Result<usize, ()> {
            self.effects.borrow_mut().push(Effect::SizeLookup);
            self.member_count
        }

        async fn leave(&self) -> Result<(), ()> {
            self.effects.borrow_mut().push(Effect::Leave);
            Ok(())
        }
    }

    async fn run_script(
        join_failures: usize,
        limit: Option<usize>,
        member_count: Result<usize, ()>,
        with_callback: bool,
    ) -> Vec<Effect> {
        let effects = RefCell::new(Vec::new());
        let room = ScriptedRoom {
            failures_left: Cell::new(join_failures),
            member_count,
            effects: &effects,
        };
        let callback = with_callback.then_some(|room: ScriptedRoom<'_>| {
            room.effects.borrow_mut().push(Effect::Callback);
            ready(Ok(()))
        });
        join_invited_room(room, limit, callback, |delay| {
            effects.borrow_mut().push(Effect::Sleep(delay.as_secs()));
            ready(())
        })
        .await;
        effects.into_inner()
    }

    async fn assert_exhausted_invite_has_only_retry_effects(with_callback: bool) {
        let expected: Vec<_> = [2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048]
            .into_iter()
            .flat_map(|delay| [Effect::Join, Effect::Sleep(delay)])
            .collect();
        // A fall-through would check the size and either leave or falsely succeed.
        for member_count in [Ok(2), Ok(3)] {
            assert_eq!(
                run_script(100, Some(2), member_count, with_callback).await,
                expected
            );
        }
    }

    #[tokio::test]
    async fn exhausted_invite_stops_without_callback() {
        assert_exhausted_invite_has_only_retry_effects(false).await;
    }

    #[tokio::test]
    async fn exhausted_invite_stops_with_callback() {
        assert_exhausted_invite_has_only_retry_effects(true).await;
    }

    #[tokio::test]
    async fn admitted_invite_notifies_only_after_success() {
        for with_callback in [false, true] {
            for (failures, limit, count, mut expected) in [
                (0, None, Ok(3), vec![Effect::Join]),
                (0, Some(2), Err(()), vec![Effect::Join, Effect::SizeLookup]),
                (
                    2,
                    Some(2),
                    Ok(2),
                    vec![
                        Effect::Join,
                        Effect::Sleep(2),
                        Effect::Join,
                        Effect::Sleep(4),
                        Effect::Join,
                        Effect::SizeLookup,
                    ],
                ),
            ] {
                if with_callback {
                    expected.push(Effect::Callback);
                }
                assert_eq!(
                    run_script(failures, limit, count, with_callback).await,
                    expected
                );
            }
        }
    }

    #[tokio::test]
    async fn over_limit_join_leaves_without_notifying() {
        for with_callback in [false, true] {
            assert_eq!(
                run_script(0, Some(2), Ok(3), with_callback).await,
                [Effect::Join, Effect::SizeLookup, Effect::Leave]
            );
        }
    }
}
