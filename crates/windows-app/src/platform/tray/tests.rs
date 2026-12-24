use std::ptr::null_mut;

use super::{DeliveryStatus, delivery_status, icon_data, set_delivery_status, set_tooltip};

#[test]
fn tray_tooltip_reflects_connection_and_authorization_changes() {
    use DeliveryStatus::*;

    for (status, english, chinese) in [
        (Ready, "Ready", "就绪"),
        (
            Disconnected,
            "Not Ready: Service unavailable",
            "未就绪：暂时无法连接服务",
        ),
        (
            Heartbeat,
            "Not Ready: Connection timed out",
            "未就绪：接收连接超时",
        ),
        (
            Suspended,
            "Not Ready: Windows suspended",
            "未就绪：Windows 已暂停",
        ),
        (
            Occupied,
            "Not Ready: Receiver already connected",
            "未就绪：接收端已连接",
        ),
        (
            Connecting,
            "Not Ready: Checking the connection",
            "未就绪：正在检查接收连接",
        ),
        (Ready, "Ready", "就绪"),
        (
            Unregistered,
            "Not Ready: No paired device",
            "未就绪：没有已配对的设备",
        ),
        (
            Credential,
            "Not Ready: Receiver credential unavailable",
            "未就绪：本地接收凭据不可用",
        ),
        (
            Revoked,
            "Not Ready: Receiver removed",
            "未就绪：此接收端已被移除",
        ),
    ] {
        set_delivery_status(status);
        assert_eq!(delivery_status(), status);

        for (use_chinese, expected) in [
            (false, format!("Pin Glide · {english}")),
            (true, format!("鹊信 · {chinese}")),
        ] {
            let mut data = icon_data(null_mut());
            set_tooltip(&mut data, use_chinese);
            let end = data.szTip.iter().position(|&unit| unit == 0).unwrap();
            assert_eq!(String::from_utf16(&data.szTip[..end]).unwrap(), expected);
        }
    }
    set_delivery_status(Unregistered);
}
