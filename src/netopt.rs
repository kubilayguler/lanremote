//! OS-level tweaks for low-latency streaming (best effort; failures are ignored).
use std::net::{SocketAddr, UdpSocket};
use std::os::windows::io::AsRawSocket;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::timeBeginPeriod;
use windows::Win32::NetworkManagement::QoS::{
    QOS_NON_ADAPTIVE_FLOW, QOS_VERSION, QOSAddSocketToFlow, QOSCloseHandle, QOSCreateHandle, QOSTrafficTypeAudioVideo,
};
use windows::Win32::NetworkManagement::WiFi::{
    WLAN_INTERFACE_INFO_LIST, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle, WlanSetInterface,
    wlan_intf_opcode_background_scan_enabled, wlan_intf_opcode_media_streaming_mode,
};
use windows::Win32::Networking::WinSock::{SOCKADDR, SOCKADDR_IN, SOCKET};

/// 1 ms timer resolution, so short sleeps and socket timeouts are precise.
pub fn precise_timers() {
    unsafe {
        timeBeginPeriod(1);
    }
}

/// While alive: Wi-Fi background scans off and media streaming mode on, on every
/// wireless interface. Background scans cause periodic 100 ms+ latency spikes.
/// Windows restores the defaults when the handle is closed (on drop).
pub struct WifiLowLatency(Option<HANDLE>);

impl WifiLowLatency {
    pub fn enable() -> Self {
        unsafe {
            let mut version = 0u32;
            let mut handle = HANDLE::default();
            if WlanOpenHandle(2, None, &mut version, &mut handle) != 0 {
                return Self(None);
            }
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            if WlanEnumInterfaces(handle, None, &mut list) == 0 && !list.is_null() {
                let n = (*list).dwNumberOfItems as usize;
                let items = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), n);
                let off: i32 = 0;
                let on: i32 = 1;
                for it in items {
                    let guid = &it.InterfaceGuid;
                    let sz = std::mem::size_of::<i32>() as u32;
                    WlanSetInterface(handle, guid, wlan_intf_opcode_background_scan_enabled, sz, &off as *const i32 as _, None);
                    WlanSetInterface(handle, guid, wlan_intf_opcode_media_streaming_mode, sz, &on as *const i32 as _, None);
                }
                WlanFreeMemory(list as *const _);
            }
            Self(Some(handle))
        }
    }
}

impl Drop for WifiLowLatency {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            unsafe {
                WlanCloseHandle(h, None);
            }
        }
    }
}

/// Marks a UDP flow as audio/video (Wi-Fi WMM video access category, DSCP where allowed).
pub struct QosFlow(Option<HANDLE>);

impl QosFlow {
    pub fn video(sock: &UdpSocket, dest: SocketAddr) -> Self {
        let SocketAddr::V4(v4) = dest else { return Self(None) };
        unsafe {
            let ver = QOS_VERSION { MajorVersion: 1, MinorVersion: 0 };
            let mut h = HANDLE::default();
            if !QOSCreateHandle(&ver, &mut h).as_bool() {
                return Self(None);
            }
            let mut sa = SOCKADDR_IN::default();
            sa.sin_family = windows::Win32::Networking::WinSock::AF_INET;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr.S_un.S_addr = u32::from(*v4.ip()).to_be();
            let mut flow = 0u32;
            let _ = QOSAddSocketToFlow(
                h,
                SOCKET(sock.as_raw_socket() as usize),
                Some(&sa as *const SOCKADDR_IN as *const SOCKADDR),
                QOSTrafficTypeAudioVideo,
                Some(QOS_NON_ADAPTIVE_FLOW),
                &mut flow,
            );
            Self(Some(h))
        }
    }
}

impl Drop for QosFlow {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            unsafe {
                let _ = QOSCloseHandle(h);
            }
        }
    }
}
