use std::collections::{HashSet, VecDeque};
use std::env;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};

const MAX_WINDOWS: usize = 4096;

pub struct Displays {
    x11: Option<String>,
    wayland_clients: Option<HashSet<u32>>,
}

impl Displays {
    pub fn current() -> Self {
        let x11 = env::var("DISPLAY")
            .ok()
            .filter(|display| !display.is_empty());
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty());
        let wayland_clients = if wayland {
            Some(x11.as_deref().map(client_pids).unwrap_or_default())
        } else {
            None
        };
        Self {
            x11,
            wayland_clients,
        }
    }

    pub fn ids_for(&self, pid: u32) -> Vec<String> {
        let Some(display) = &self.x11 else {
            return Vec::new();
        };
        if self
            .wayland_clients
            .as_ref()
            .is_some_and(|clients| !clients.contains(&pid))
        {
            return Vec::new();
        }
        vec![format!(
            "x11:{}",
            display.chars().take(120).collect::<String>()
        )]
    }
}

fn client_pids(display: &str) -> HashSet<u32> {
    let mut pids = HashSet::new();
    // Use a temporary read-only X11 client so a discovery pass cannot keep XWayland running.
    let Ok((connection, screen)) = x11rb::connect(Some(display)) else {
        return pids;
    };
    let Some(root) = connection
        .setup()
        .roots
        .get(screen)
        .map(|screen| screen.root)
    else {
        return pids;
    };
    let Some(atom) = connection
        .intern_atom(true, b"_NET_WM_PID")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
        .filter(|atom| *atom != 0)
    else {
        return pids;
    };
    let mut pending = VecDeque::new();
    let mut seen = HashSet::new();
    let enqueue = |window: Window, queue: &mut VecDeque<Window>, seen: &mut HashSet<Window>| {
        if let Some(tree) = connection
            .query_tree(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            for child in tree.children {
                if seen.len() >= MAX_WINDOWS {
                    break;
                }
                if seen.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    };
    enqueue(root, &mut pending, &mut seen);
    while let Some(window) = pending.pop_front() {
        if let Some(reply) = connection
            .get_property(false, window, atom, AtomEnum::ANY, 0, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            if let Some(pid) = reply
                .value32()
                .and_then(|mut values| values.next())
                .filter(|pid| *pid != 0)
            {
                pids.insert(pid);
            }
        }
        if seen.len() < MAX_WINDOWS {
            enqueue(window, &mut pending, &mut seen);
        }
    }
    pids
}
