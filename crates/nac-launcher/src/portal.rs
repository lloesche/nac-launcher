//! Pure browser-portal D-Bus responder (`conn.brw.IBrowser` and `conn.brw.IWebPageWindow`).
//!
//! Portal calls are always answered immediately with no I/O or dependency on Wayland or systemd
//! so a late compositor never holds up lighting the Connect Apps button.

use nac_dbus::{Body, MethodCall};

use crate::layout::LAYOUT;

/// System D-Bus name owned by the launcher (and watched by `WebBrowserFactory`).
pub const PORTAL_BUS_NAME: &str = "conn.brw.Browser1000000";

/// Wayland IVI surface name and D-Bus page-window path expected by `PortalBrowserApplication`.
pub const PAGE_WINDOW_PATH: &str = nac_app::runtime::handover::WINDOW_SURFACE_NAME;

/// Signal emitted in response to a portal method call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalSignal {
    pub path: &'static str,
    pub interface: &'static str,
    pub member: &'static str,
    pub body: Body,
}

/// Immediate pure answer to one incoming portal D-Bus method call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalResponse {
    pub reply: Body,
    pub signals: Vec<PortalSignal>,
    pub visibility_changed: Option<bool>,
}

fn err_struct_body(code: i32) -> Body {
    let mut b = Body::new();
    let _ = b.structure(|s| {
        s.int32(code);
        Ok(())
    });
    b
}

/// Computes the immediate reply and follow-up signals for a portal D-Bus method call.
///
/// `createPageWindow` succeeds as often as the portal calls it.
pub fn portal_response(call: &MethodCall, visible: &mut bool) -> PortalResponse {
    let mut signals = Vec::new();
    let mut visibility_changed = None;

    let reply = match (call.interface.as_deref(), call.member.as_str()) {
        (Some("conn.brw.IBrowser"), "createPageWindow") => {
            let mut rep = Body::new();
            let _ = rep.structure(|s| {
                s.int32(0);
                Ok(())
            });
            rep.int64(1);

            let mut sig = Body::new();
            sig.int64(1);
            let _ = sig.structure(|s| {
                s.int32(0);
                Ok(())
            });
            signals.push(PortalSignal {
                path: "/Browser",
                interface: "conn.brw.IBrowser",
                member: "onPageWindowCreated",
                body: sig,
            });
            rep
        }
        (Some("conn.brw.IBrowser"), "getState") => err_struct_body(1),
        (Some("conn.brw.IBrowser"), "getPageWindows") => {
            let mut rep = Body::new();
            let _ = rep.structure(|s| {
                s.int32(0);
                Ok(())
            });
            let _ = rep.array("x", |a| {
                a.int64(1);
                Ok(())
            });
            rep
        }
        (Some("conn.brw.IBrowser"), "getStat") => {
            let mut rep = Body::new();
            let _ = rep.structure(|s| {
                s.uint16(0);
                for _ in 0..5 {
                    s.uint64(0);
                }
                Ok(())
            });
            rep
        }
        (Some("conn.brw.IBrowser"), "getPrivacyMode") => {
            let mut rep = Body::new();
            rep.bool(false);
            rep
        }
        (Some("conn.brw.IWebPageWindow"), "load") => {
            signals.push(PortalSignal {
                path: PAGE_WINDOW_PATH,
                interface: "conn.brw.IWebPageWindow",
                member: "onLoadStarted",
                body: Body::new(),
            });
            let mut prog = Body::new();
            prog.int32(100);
            signals.push(PortalSignal {
                path: PAGE_WINDOW_PATH,
                interface: "conn.brw.IWebPageWindow",
                member: "onLoadProgress",
                body: prog,
            });
            let mut fin = Body::new();
            fin.bool(true);
            signals.push(PortalSignal {
                path: PAGE_WINDOW_PATH,
                interface: "conn.brw.IWebPageWindow",
                member: "onLoadFinished",
                body: fin,
            });
            err_struct_body(0)
        }
        (Some("conn.brw.IWebPageWindow"), "setVisible") => {
            if let Ok(mut r) = call.body.reader("b")
                && let Ok(v) = r.bool()
            {
                *visible = v;
                visibility_changed = Some(v);
            }
            let mut sig = Body::new();
            sig.bool(*visible);
            signals.push(PortalSignal {
                path: PAGE_WINDOW_PATH,
                interface: "conn.brw.IWebPageWindow",
                member: "onVisibilityChanged",
                body: sig,
            });
            err_struct_body(0)
        }
        (Some("conn.brw.IWebPageWindow"), "getVisible") => {
            let mut rep = Body::new();
            rep.bool(*visible);
            rep
        }
        (Some("conn.brw.IWebPageWindow"), "getFocused") => {
            let mut rep = Body::new();
            rep.bool(false);
            rep
        }
        (Some("conn.brw.IWebPageWindow"), "getGeometry") => {
            let mut rep = Body::new();
            let _ = rep.structure(|s| {
                s.int32(0);
                Ok(())
            });
            let _ = rep.structure(|s| {
                s.int32(0).int32(55).int32(LAYOUT.width).int32(LAYOUT.height);
                Ok(())
            });
            rep
        }
        _ => err_struct_body(0),
    };

    PortalResponse { reply, signals, visibility_changed }
}

#[cfg(test)]
mod tests {
    use nac_dbus::Serial;

    use super::*;

    fn call(iface: &str, member: &str, body: Body) -> MethodCall {
        MethodCall {
            serial: Serial(7),
            path: "/Browser".to_owned(),
            interface: Some(iface.to_owned()),
            member: member.to_owned(),
            sender: Some(":1.5".to_owned()),
            body,
        }
    }

    #[test]
    fn portal_create_page_window_and_load_answer_immediately_every_time() {
        let mut visible = false;

        for _ in 0..3 {
            let resp = portal_response(
                &call("conn.brw.IBrowser", "createPageWindow", Body::new()),
                &mut visible,
            );
            assert_eq!(resp.reply.signature(), "(i)x");
            assert_eq!(resp.signals.len(), 1);
            assert_eq!(resp.signals[0].member, "onPageWindowCreated");
        }

        let load =
            portal_response(&call("conn.brw.IWebPageWindow", "load", Body::new()), &mut visible);
        assert_eq!(load.signals.len(), 3);
        assert_eq!(load.signals[2].member, "onLoadFinished");
    }
}
