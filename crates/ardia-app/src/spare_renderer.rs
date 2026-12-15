use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ardia_engine::{BrowserEngine, EngineProfileId, ProfileCommand};
use ardia_state::{BrowserState, WindowId};

use crate::coordinator::AppCoordinator;
use crate::system_state::MemoryPressure;

pub const SPARE_RENDERER_REWARM_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub struct SpareRendererBook {
    launch_warmed: bool,
    windows_typing: HashSet<WindowId>,
    warmed_at: HashMap<EngineProfileId, Instant>,
}

impl SpareRendererBook {
    fn newly_typing(&mut self, typing: HashSet<WindowId>) -> Vec<WindowId> {
        let opened = typing.difference(&self.windows_typing).cloned().collect();
        self.windows_typing = typing;
        opened
    }

    fn take_launch(&mut self) -> bool {
        !std::mem::replace(&mut self.launch_warmed, true)
    }

    fn may_warm(&mut self, profile: EngineProfileId, now: Instant) -> bool {
        let recently = self
            .warmed_at
            .get(&profile)
            .is_some_and(|at| now.duration_since(*at) < SPARE_RENDERER_REWARM_AFTER);
        if recently {
            return false;
        }
        self.warmed_at.insert(profile, now);
        true
    }
}

fn windows_about_to_navigate(state: &BrowserState) -> HashSet<WindowId> {
    state
        .windows
        .values()
        .filter(|window| window.kind.has_tabs())
        .filter(|window| {
            window.chrome.command_bar.open
                || window
                    .active_tab()
                    .and_then(|tab| state.tab(tab.as_str()))
                    .is_some_and(|tab| crate::tab_lifecycle::is_blank_new_tab(tab))
        })
        .map(|window| window.id.clone())
        .collect()
}

impl AppCoordinator {
    pub(crate) fn warm_spare_renderers(
        &self,
        state: &BrowserState,
        engine: &Arc<dyn BrowserEngine>,
        front: Option<&WindowId>,
        now: Instant,
    ) {
        let profiles: Vec<EngineProfileId> = {
            let mut bridge = self.bridge.lock();
            let bridge = &mut *bridge;
            let book = &mut bridge.lifecycle;
            let mut windows = book.spare.newly_typing(windows_about_to_navigate(state));
            let under_pressure = book
                .system
                .is_some_and(|system| system.memory_pressure != MemoryPressure::Normal);
            if !book.settled(now) || under_pressure {
                return;
            }
            if book.spare.take_launch() {
                windows.extend(front.cloned());
            }
            windows
                .iter()
                .filter_map(|window| state.window(window.as_str()))
                .filter_map(|window| bridge.profiles.engine_of(&window.profile_id))
                .filter(|profile| book.spare.may_warm(*profile, now))
                .collect()
        };
        for profile in profiles {
            if let Err(problem) = engine.profile_command(profile, ProfileCommand::WarmSpareRenderer)
            {
                log::debug!("no spare renderer for {profile}: {problem}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab_lifecycle::LAUNCH_SETTLES_AFTER;
    use crate::tab_lifecycle::tests::World;
    use ardia_engine::mock::MockCall;
    use ardia_state::actions::Action;
    use ardia_state::windows::CommandBarState;

    fn warms(world: &World) -> usize {
        world
            .engine
            .calls()
            .into_iter()
            .filter(|call| {
                matches!(
                    call,
                    MockCall::Profile(_, ProfileCommand::WarmSpareRenderer)
                )
            })
            .count()
    }

    fn set_bar(world: &World, window: &WindowId, open: bool) {
        world.app.dispatch_quietly(Action::SetCommandBar {
            window: window.clone(),
            state: CommandBarState {
                open,
                ..CommandBarState::default()
            },
        });
    }

    fn pass(world: &World, window: &WindowId, now: Instant) {
        let state = world.app.store().snapshot();
        let engine: Arc<dyn BrowserEngine> = world.engine.clone();
        world
            .app
            .warm_spare_renderers(&state, &engine, Some(window), now);
    }

    fn launched_world() -> (World, WindowId, Instant, Instant) {
        let before_boot = Instant::now();
        let world = World::new(0);
        let settled = Instant::now() + LAUNCH_SETTLES_AFTER;
        world.app.bridge.lock().lifecycle.spare = SpareRendererBook::default();
        let window = world.app.store().snapshot().window_order[0].clone();
        (world, window, before_boot, settled)
    }

    #[test]
    fn warms_once_when_launch_settles_and_throttles_repeated_address_bar_opens() {
        let (world, window, before_boot, settled) = launched_world();
        let before = warms(&world);

        pass(&world, &window, before_boot);
        assert_eq!(warms(&world), before);

        pass(&world, &window, settled);
        assert_eq!(warms(&world), before + 1);
        pass(&world, &window, settled + Duration::from_millis(10));
        assert_eq!(warms(&world), before + 1);

        for step in 1..=3u64 {
            set_bar(&world, &window, true);
            pass(&world, &window, settled + Duration::from_millis(100 * step));
            set_bar(&world, &window, false);
            pass(
                &world,
                &window,
                settled + Duration::from_millis(100 * step + 50),
            );
        }
        assert_eq!(warms(&world), before + 1);

        let later = settled + SPARE_RENDERER_REWARM_AFTER + Duration::from_millis(500);
        set_bar(&world, &window, true);
        pass(&world, &window, later);
        assert_eq!(warms(&world), before + 2);
        pass(&world, &window, later + SPARE_RENDERER_REWARM_AFTER);
        assert_eq!(warms(&world), before + 2);
    }

    #[test]
    fn skips_warming_under_memory_pressure() {
        let (world, window, _, settled) = launched_world();
        world
            .app
            .bridge
            .lock()
            .lifecycle
            .system
            .as_mut()
            .expect("the system state")
            .memory_pressure = MemoryPressure::Warning;
        let before = warms(&world);
        set_bar(&world, &window, true);
        pass(&world, &window, settled);
        assert_eq!(warms(&world), before);
    }
}
