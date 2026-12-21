// Adapted from Freefall clients/linux/src/{atspi,atspi_dbus}.rs at 8fc22dd:
// bus discovery, process binding, screen extents and state checks.
// See licenses/Freefall-MIT.txt.
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use zbus::{
    blocking::{Connection, connection::Builder},
    zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type},
};

const ADDRESS: &str = "org.a11y.Bus";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TIMEOUT: Duration = Duration::from_millis(100);
type Object = (String, OwnedObjectPath);

pub struct Element {
    pub role: &'static str,
    pub name: Option<String>,
    pub states: Vec<&'static str>,
    pub rect: Option<[i32; 4]>,
}

pub struct Tree {
    pub elements: Vec<Element>,
    pub masks: Vec<[i32; 4]>,
}

struct Source {
    conn: Connection,
    stop: Instant,
}

impl Source {
    fn call<B: Serialize + DynamicType, R: DeserializeOwned + Type>(
        &self,
        bus: &str,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
    ) -> Option<R> {
        if Instant::now() >= self.stop {
            return None;
        }
        call(&self.conn, bus, path, iface, method, body)
    }

    fn get(&self, object: &Object, property: &str) -> Option<OwnedValue> {
        self.call(
            &object.0,
            object.1.as_str(),
            "org.freedesktop.DBus.Properties",
            "Get",
            &(ACCESSIBLE, property),
        )
    }

    fn children(&self, object: &Object, limit: i32) -> Vec<Object> {
        let count = self
            .get(object, "ChildCount")
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or_default();
        (0..count.min(limit))
            .map_while(|i| {
                self.call(
                    &object.0,
                    object.1.as_str(),
                    ACCESSIBLE,
                    "GetChildAtIndex",
                    &(i,),
                )
            })
            .collect()
    }

    fn rect(&self, object: &Object) -> Option<[i32; 4]> {
        let (x, y, w, h) = self.call(
            &object.0,
            object.1.as_str(),
            COMPONENT,
            "GetExtents",
            &(0u32,),
        )?;
        (w > 0 && h > 0).then_some([x, y, w, h])
    }
}

fn call<B: Serialize + DynamicType, R: DeserializeOwned + Type>(
    conn: &Connection,
    bus: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Option<R> {
    conn.call_method(Some(bus), path, Some(iface), method, body)
        .ok()?
        .body()
        .deserialize()
        .ok()
}

pub fn read(pid: u32, rect: [i32; 4], deadline: Instant) -> Option<Tree> {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS")?;
    let stop = deadline.min(Instant::now() + Duration::from_millis(450));
    static SOURCE_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    // The D-Bus authentication handshake itself can stall before method
    // timeouts apply. Let that single worker drain without withholding pixels.
    std::thread::Builder::new()
        .name("vision-atspi".into())
        .spawn(move || {
            let result = SOURCE_SLOT
                .try_lock()
                .ok()
                .and_then(|_guard| read_bus(pid, rect, stop));
            let _ = sender.send(result);
        })
        .ok()?;
    receiver
        .recv_timeout(stop.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

fn read_bus(pid: u32, rect: [i32; 4], stop: Instant) -> Option<Tree> {
    let session = Builder::session()
        .ok()?
        .method_timeout(TIMEOUT)
        .build()
        .ok()?;
    if Instant::now() >= stop {
        return None;
    }
    let address: String = call(
        &session,
        ADDRESS,
        "/org/a11y/bus",
        ADDRESS,
        "GetAddress",
        &(),
    )?;
    let conn = Builder::address(address.as_str())
        .ok()?
        .method_timeout(TIMEOUT)
        .build()
        .ok()?;
    let src = Source { conn, stop };
    let root = (REGISTRY.into(), OwnedObjectPath::try_from(ROOT).ok()?);
    let mut matching = src.children(&root, 32).into_iter().filter(|object| {
        object.0.starts_with(':')
            && src.call::<_, u32>(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                &(&object.0,),
            ) == Some(pid)
    });
    let application = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    // Require one geometrically matched top-level accessible from the X11 PID.
    let mut windows = src
        .children(&application, 12)
        .into_iter()
        .filter(|object| object.0 == application.0 && src.rect(object) == Some(rect));
    let window = windows.next()?;
    if windows.next().is_some() {
        return None;
    }
    let mut tree = Tree {
        elements: Vec::new(),
        masks: Vec::new(),
    };
    let mut pending = vec![(window, 0)];
    let mut visited = 0;
    while let Some((object, depth)) = pending.pop() {
        if visited == 64 || Instant::now() >= stop {
            break;
        }
        if object.0 != application.0 {
            continue;
        }
        visited += 1;
        let numeric: u32 = src
            .call(&object.0, object.1.as_str(), ACCESSIBLE, "GetRole", &())
            .unwrap_or_default();
        let states: Vec<u32> = src
            .call(&object.0, object.1.as_str(), ACCESSIBLE, "GetState", &())
            .unwrap_or_default();
        let bit = |b: u32| states.first().is_some_and(|word| word & (1 << b) != 0);
        let role: String = src
            .call(&object.0, object.1.as_str(), ACCESSIBLE, "GetRoleName", &())
            .unwrap_or_default();
        if numeric == 40 || role == "password text" || bit(7) {
            if let Some(bounds) = src.rect(&object).and_then(|r| clip(r, rect)) {
                tree.masks.push(bounds);
            }
            continue;
        }
        let known_role = match role.as_str() {
            "push button" | "button" | "toggle button" => Some("button"),
            "check box" => Some("checkbox"),
            "radio button" => Some("radio"),
            "page tab" => Some("tab"),
            _ => None,
        };
        if let Some(role) = known_role.filter(|_| bit(25) && bit(30) && tree.elements.len() < 16) {
            let rect = src.rect(&object).and_then(|r| clip(r, rect));
            let name = src
                .get(&object, "Name")
                .and_then(|v| String::try_from(v).ok())
                .map(|s| {
                    s.chars()
                        .filter(|c| !c.is_control())
                        .take(72)
                        .collect::<String>()
                })
                .filter(|s| !s.trim().is_empty());
            tree.elements.push(Element {
                role,
                name,
                rect,
                states: [
                    (8, "enabled"),
                    (12, "focused"),
                    (4, "checked"),
                    (30, "visible"),
                ]
                .into_iter()
                .filter_map(|(n, name)| bit(n).then_some(name))
                .collect(),
            });
        }
        if depth < 8 {
            pending.extend(
                src.children(&object, 16)
                    .into_iter()
                    .rev()
                    .map(|child| (child, depth + 1)),
            );
        }
    }
    Some(tree)
}

fn clip(rect: [i32; 4], window: [i32; 4]) -> Option<[i32; 4]> {
    let [x, y, w, h] = rect;
    let [left, top, width, height] = window;
    let x1 = x.max(left);
    let y1 = y.max(top);
    let x2 = x.saturating_add(w).min(left + width);
    let y2 = y.saturating_add(h).min(top + height);
    (x2 > x1 && y2 > y1).then(|| [x1, y1, x2 - x1, y2 - y1])
}
