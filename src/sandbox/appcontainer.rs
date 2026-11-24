//! The AppContainer sandbox backend: the policy Meka describes and the process security
//! environment Windows enforces from it. What does not touch the OS, the policy, its encoding and
//! the UI restrictions, is compiled and tested everywhere; the API itself is Windows-only.
//!
//! The environment is the OS's: `CreateProcessSecurityEnvironment` in `processmodel.dll` takes a
//! FlatBuffers blob (file identifier `PSEC`, schema 1.0 or 1.1) and hands back a handle that a
//! `CreateProcessW` attribute attaches to a child, which then runs as an AppContainer under the
//! blob's filesystem grants, network policy and UI restrictions, descendants included. The schema
//! is Microsoft's, vendored by mxc as `ProcessSecurityEnvironment.fbs`; the facts the policy
//! rests on were measured on build 26300 and are recorded in the shell page.
#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "only the Windows spawn calls this module; what does not touch the OS is tested \
                  on every platform"
    )
)]

use std::path::PathBuf;

use crate::config::Network;

/// The `JOB_OBJECT_UILIMIT_*` bits every supported build takes, as one mask: handles to USER
/// objects outside the job, reading and writing the clipboard, system parameters, display
/// settings, global atoms, desktop switches and exiting Windows.
pub(crate) const UI_RESTRICTIONS_CLASSIC: u32 = 0xff;
/// `JOB_OBJECT_UILIMIT_IME`: the input method editor is out of reach.
pub(crate) const UI_RESTRICTION_IME: u32 = 0x100;
/// The build that introduced [`UI_RESTRICTION_IME`], Windows 11 22H2.
const IME_BUILD: u32 = 22621;
/// `JOB_OBJECT_UILIMIT_INJECTION`: `SendInput` and its kin are refused.
pub(crate) const UI_RESTRICTION_INJECTION: u32 = 0x200;
/// The build that introduced [`UI_RESTRICTION_INJECTION`], Windows 11 24H2.
const INJECTION_BUILD: u32 = 26100;

/// The UI restrictions a confined command runs under on OS build `build`: the classic bits on
/// every build, and each newer bit from the build that introduced it, because the kernel refuses
/// a bit it does not know and the spawn would fail with it. One definition for the token backend's
/// job and the AppContainer spec, so a command is kept off the desktop the same way on both.
pub(crate) fn ui_restrictions_for_build(build: u32) -> u32 {
    let mut restrictions = UI_RESTRICTIONS_CLASSIC;
    if build >= IME_BUILD {
        restrictions |= UI_RESTRICTION_IME;
    }
    if build >= INJECTION_BUILD {
        restrictions |= UI_RESTRICTION_INJECTION;
    }
    restrictions
}

/// The UI restrictions for the build this process runs on; the classic bits alone where the build
/// cannot be read.
#[cfg(windows)]
pub(crate) fn ui_restrictions_here() -> u32 {
    ui_restrictions_for_build(os_build_number().unwrap_or(0))
}

/// This OS's build number from `RtlGetVersion`, which answers for the kernel where `GetVersionExW`
/// answers for the process's manifest. `None` where ntdll does not export it.
#[cfg(windows)]
pub(crate) fn os_build_number() -> Option<u32> {
    use windows_sys::Win32::System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        SystemInformation::OSVERSIONINFOW,
    };
    type RtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: the name is a NUL-terminated UTF-16 string, and ntdll is mapped into every process.
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: the export name is NUL-terminated and the module handle is live for the process.
    let function = unsafe { GetProcAddress(module, c"RtlGetVersion".as_ptr().cast()) }?;
    // SAFETY: `RtlGetVersion` has this signature on every Windows that exports it.
    let function: RtlGetVersion = unsafe { std::mem::transmute(function) };
    // SAFETY: an all-zero block with its size set is what the function fills in.
    let mut information: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    information.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: the block is complete, correctly sized and outlives the call.
    if unsafe { function(&raw mut information) } != 0 {
        return None;
    }
    Some(information.dwBuildNumber)
}

/// The schema major version this backend speaks; the minor is negotiated at probe time.
pub(crate) const SCHEMA_MAJOR: u16 = 1;
/// The first minor with the ingress table, whose loopback exemption is what lets a command reach
/// this machine's own addresses: what `host` needs, so auto-pick requires it.
pub(crate) const SCHEMA_MINOR_WITH_INGRESS: u16 = 1;
/// `QueryProcessSecurityEnvironmentSupport` flag: `fs_deny` is honored. Without it Meka's
/// directories cannot be hidden, so the probe refuses the backend.
pub(crate) const SUPPORT_FILESYSTEM_DENY: u64 = 0x1;

/// The AppContainer capabilities a command with network access carries: the internet and the
/// private network as Windows classifies them. Measured: traffic needs both the capability and an
/// egress table that allows it, and the capability alone or the table alone cuts everything off,
/// DNS included.
const NETWORK_CAPABILITIES: [&str; 2] = ["internetClient", "privateNetworkClientServer"];

/// What the environment enforces for one command, in Meka's own terms, encoded by [`encode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Policy {
    /// Schema major and minor.
    pub(crate) version: (u16, u16),
    /// AppContainer capability names, in the order they are joined.
    pub(crate) capabilities: Vec<String>,
    /// The `JOB_OBJECT_UILIMIT_*` mask; see [`ui_restrictions_for_build`].
    pub(crate) ui_restrictions: u32,
    /// Where the command writes: the workspace roots at `workspace`, nothing at `read`.
    pub(crate) read_write: Vec<String>,
    /// Where the command reads: every drive root where reads are not confined, else the readable
    /// paths. A root grant cascades over the whole drive, measured.
    pub(crate) read_only: Vec<String>,
    /// What the command cannot reach even under a grant above it: Meka's own directories. A deny
    /// beats a read-only grant and hides the listing, measured.
    pub(crate) deny: Vec<String>,
    /// The egress and ingress tables.
    pub(crate) network: NetworkTables,
}

/// The network policy's two tables. Egress is default-allow or default-deny with no rules, since
/// Meka's setting is all or nothing; ingress exists from schema 1.1 and is what carries the
/// loopback exemption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkTables {
    pub(crate) egress_allow: bool,
    pub(crate) ingress: Option<Ingress>,
}

/// The ingress table: inbound connections, and this machine's own addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ingress {
    pub(crate) allow: bool,
    pub(crate) host_loopback: bool,
}

/// What a policy is built from: the confinement's paths, the machine's drives, Meka's own
/// directories and the network the backend holds (`sandbox::held_network`), with the negotiated
/// schema version and the build's UI mask.
pub(crate) struct PolicyInputs<'a> {
    pub(crate) version: (u16, u16),
    pub(crate) network: Network,
    pub(crate) writable: &'a [PathBuf],
    /// `None` where reads reach everywhere.
    pub(crate) readable: Option<&'a [PathBuf]>,
    pub(crate) drive_roots: &'a [PathBuf],
    pub(crate) private: &'a [PathBuf],
    pub(crate) ui_restrictions: u32,
}

/// The policy for one command: writes beneath the workspace roots alone, reads everywhere or
/// beneath the readable paths, Meka's directories denied either way, and the network as held.
///
/// A path a read-write root covers is left off the read-only list: the readable set carries the
/// workspace roots too, and the environment holds a path named on both lists as read-only
/// (measured), which would deny the workspace its own writes. A read-only grant above a
/// read-write root is fine, and is what reads everywhere with a writable workspace looks like.
pub(crate) fn policy_for(inputs: &PolicyInputs<'_>) -> Policy {
    let paths = |list: &[PathBuf]| -> Vec<String> {
        list.iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    };
    let read_only: Vec<PathBuf> = inputs
        .readable
        .unwrap_or(inputs.drive_roots)
        .iter()
        .filter(|path| !inputs.writable.iter().any(|root| path.starts_with(root)))
        .cloned()
        .collect();
    let reaches_network = inputs.network != Network::None;
    let capabilities = if reaches_network {
        NETWORK_CAPABILITIES.map(str::to_string).to_vec()
    } else {
        Vec::new()
    };
    // The ingress table is what tells `host` from `remote`: with the loopback exemption a command
    // reaches this machine's own addresses, without it only other machines. Schema 1.0 has no
    // table, so there `host` is held as `remote`, which `held_network` says before this runs.
    let ingress = match inputs.network {
        Network::Host if inputs.version.1 >= SCHEMA_MINOR_WITH_INGRESS => Some(Ingress {
            allow: true,
            host_loopback: true,
        }),
        Network::Remote if inputs.version.1 >= SCHEMA_MINOR_WITH_INGRESS => Some(Ingress {
            allow: false,
            host_loopback: false,
        }),
        _ => None,
    };
    Policy {
        version: inputs.version,
        capabilities,
        ui_restrictions: inputs.ui_restrictions,
        read_write: paths(inputs.writable),
        read_only: paths(&read_only),
        deny: paths(inputs.private),
        network: NetworkTables {
            egress_allow: reaches_network,
            ingress,
        },
    }
}

/// The blob's file identifier, the four bytes after the root offset.
const FILE_IDENTIFIER: &[u8; 4] = b"PSEC";
/// `FilterAction::allow`; `deny` is 0 and the default, so it is never written.
const FILTER_ALLOW: i8 = 1;

/// A FlatBuffers writer for this one schema, written forward from the buffer's start rather than
/// back to front as a general builder does: a table's offsets to its children are unsigned and
/// point forward, so each table is written with placeholders and patched once its children have
/// a position. One schema with four tables, scalars, strings and string vectors is small enough
/// to write by hand, and the alternative, the `flatbuffers` crate with generated bindings, would
/// add a dependency for a blob the test reader below can check.
struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn position(&self) -> usize {
        self.bytes.len()
    }

    fn align(&mut self, alignment: usize) {
        while !self.bytes.len().is_multiple_of(alignment) {
            self.bytes.push(0);
        }
    }

    fn put_u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn put_u16(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// A placeholder for an offset to a child written later; its position, for [`Self::patch`].
    fn reserve(&mut self) -> usize {
        let at = self.position();
        self.put_u32(0);
        at
    }

    /// Point the placeholder at `at` to the object at `target`: a `uoffset` is relative to its
    /// own position.
    fn patch(&mut self, at: usize, target: usize) {
        let offset = (target - at) as u32;
        if let Some(slot) = self.bytes.get_mut(at..at + 4) {
            slot.copy_from_slice(&offset.to_le_bytes());
        }
    }

    /// A vtable followed by the start of its table: the table's `soffset` back to the vtable is
    /// written, and the caller writes the inline fields right after, up to `inline_size`. `slots`
    /// are each field's offset within the table in schema order, 0 for an absent field.
    fn put_table(&mut self, slots: &[u16], inline_size: u16, alignment: usize) -> usize {
        self.align(2);
        let vtable = self.position();
        self.put_u16((4 + 2 * slots.len()) as u16);
        self.put_u16(inline_size);
        for slot in slots {
            self.put_u16(*slot);
        }
        self.align(alignment);
        let table = self.position();
        self.bytes
            .extend_from_slice(&((table - vtable) as i32).to_le_bytes());
        table
    }

    fn put_string(&mut self, text: &str) -> usize {
        self.align(4);
        let at = self.position();
        self.put_u32(text.len() as u32);
        self.bytes.extend_from_slice(text.as_bytes());
        self.put_u8(0);
        at
    }

    /// A vector of strings: the length, one offset per element, then the strings.
    fn put_strings(&mut self, items: &[String]) -> usize {
        self.align(4);
        let at = self.position();
        self.put_u32(items.len() as u32);
        let slots: Vec<usize> = items.iter().map(|_| self.reserve()).collect();
        for (slot, item) in slots.into_iter().zip(items) {
            let target = self.put_string(item);
            self.patch(slot, target);
        }
        at
    }
}

/// The root table's inline layout: the `soffset`, the version struct, the 8-aligned mask, then
/// one offset slot per child. Written whole whether or not a child is present; the vtable says
/// which slots count.
const ROOT_VERSION: u16 = 4;
const ROOT_UI_RESTRICTIONS: u16 = 8;
const ROOT_CAPABILITIES: u16 = 16;
const ROOT_READ_WRITE: u16 = 20;
const ROOT_READ_ONLY: u16 = 24;
const ROOT_DENY: u16 = 28;
const ROOT_NETWORK_POLICY: u16 = 32;
const ROOT_INLINE_SIZE: u16 = 36;

/// `policy` as the blob `CreateProcessSecurityEnvironment` takes.
pub(crate) fn encode(policy: &Policy) -> Vec<u8> {
    let mut writer = Writer { bytes: Vec::new() };
    let root_slot = writer.reserve();
    writer.bytes.extend_from_slice(FILE_IDENTIFIER);

    let present = |has: bool, at: u16| if has { at } else { 0 };
    // Schema order: version, capabilities, disallow_win32k_system_calls (left at its default:
    // it kills PowerShell outright, measured), ui_restrictions, fs_read_write, fs_read_only,
    // fs_deny, network_policy, fs_enumerate (unused).
    let slots = [
        ROOT_VERSION,
        present(!policy.capabilities.is_empty(), ROOT_CAPABILITIES),
        0,
        ROOT_UI_RESTRICTIONS,
        present(!policy.read_write.is_empty(), ROOT_READ_WRITE),
        present(!policy.read_only.is_empty(), ROOT_READ_ONLY),
        present(!policy.deny.is_empty(), ROOT_DENY),
        ROOT_NETWORK_POLICY,
        0,
    ];
    let root = writer.put_table(&slots, ROOT_INLINE_SIZE, 8);
    writer.patch(root_slot, root);
    writer.put_u16(policy.version.0);
    writer.put_u16(policy.version.1);
    writer.put_u64(u64::from(policy.ui_restrictions));
    let capabilities_slot = writer.reserve();
    let read_write_slot = writer.reserve();
    let read_only_slot = writer.reserve();
    let deny_slot = writer.reserve();
    let network_slot = writer.reserve();

    if !policy.capabilities.is_empty() {
        let target = writer.put_string(&policy.capabilities.join(","));
        writer.patch(capabilities_slot, target);
    }
    for (slot, items) in [
        (read_write_slot, &policy.read_write),
        (read_only_slot, &policy.read_only),
        (deny_slot, &policy.deny),
    ] {
        if !items.is_empty() {
            let target = writer.put_strings(items);
            writer.patch(slot, target);
        }
    }
    let target = put_network_policy(&mut writer, &policy.network);
    writer.patch(network_slot, target);
    writer.bytes
}

/// The `NetworkPolicy` table: `proxy` and `allowed_appcontainer_peer` absent, `egress` always,
/// `ingress` where the tables say.
fn put_network_policy(writer: &mut Writer, tables: &NetworkTables) -> usize {
    let table = writer.put_table(&[0, 4, 0, present_slot(tables.ingress.is_some(), 8)], 12, 4);
    let egress_slot = writer.reserve();
    let ingress_slot = writer.reserve();

    // `EndpointPolicy`: `default_action`, with `allow` and `deny` rule lists absent. The byte is
    // written either way so the table holds the inline size its vtable states; the vtable alone
    // says whether it counts.
    let egress = writer.put_table(&[present_slot(tables.egress_allow, 4), 0, 0], 5, 4);
    writer.put_u8(if tables.egress_allow {
        FILTER_ALLOW as u8
    } else {
        0
    });
    writer.patch(egress_slot, egress);

    // `IngressPolicy`: `default_action` and `host_loopback`, each written only as `allow`.
    if let Some(ingress) = tables.ingress {
        let table = writer.put_table(
            &[
                present_slot(ingress.allow, 4),
                present_slot(ingress.host_loopback, 5),
            ],
            6,
            4,
        );
        writer.put_u8(if ingress.allow { FILTER_ALLOW as u8 } else { 0 });
        writer.put_u8(if ingress.host_loopback {
            FILTER_ALLOW as u8
        } else {
            0
        });
        writer.patch(ingress_slot, table);
    }
    table
}

fn present_slot(has: bool, at: u16) -> u16 {
    if has { at } else { 0 }
}

/// Every drive letter in a `GetLogicalDrives` mask, as a root path: bit 0 is `A:`.
pub(crate) fn drive_roots_from(mask: u32) -> Vec<PathBuf> {
    (0..26u32)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| PathBuf::from(format!("{}:\\", char::from(b'A' + bit as u8))))
        .collect()
}

/// Whether a window station needs the AppContainer grant: every one but the interactive
/// `WinSta0`, which already carries the ALL APPLICATION PACKAGES access and the Low label a
/// confined child needs to load `user32`, and which Meka never touches.
pub(crate) fn needs_window_station_grant(name: &str) -> bool {
    !name.eq_ignore_ascii_case("WinSta0")
}

/// The drive roots this machine reports, read per command: what a command reads where reads are
/// not confined.
#[cfg(windows)]
pub(crate) fn drive_roots() -> Vec<PathBuf> {
    // SAFETY: no arguments, no preconditions.
    drive_roots_from(unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() })
}

/// `CreateProcessSecurityEnvironment(spec, size, flags, out handle) -> HRESULT`.
#[cfg(windows)]
type CreateFn = unsafe extern "system" fn(
    *const core::ffi::c_void,
    u32,
    u32,
    *mut windows_sys::Win32::Foundation::HANDLE,
) -> i32;
/// `CloseProcessSecurityEnvironment(handle)`.
#[cfg(windows)]
type CloseFn = unsafe extern "system" fn(windows_sys::Win32::Foundation::HANDLE);
/// `QueryProcessSecurityEnvironmentSupport(out flags) -> HRESULT`.
#[cfg(windows)]
type QueryFn = unsafe extern "system" fn(*mut u64) -> i32;
/// `IsProcessSecurityEnvironmentVersionSupported(major, out available, out minor) -> HRESULT`.
#[cfg(windows)]
type VersionFn = unsafe extern "system" fn(u32, *mut u8, *mut u32) -> i32;

/// The four exports of `processmodel.dll`, resolved once per process. The module is never freed:
/// the function pointers are held for the process's lifetime.
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct Api {
    create: CreateFn,
    close: CloseFn,
    query: QueryFn,
    version: VersionFn,
}

#[cfg(windows)]
impl Api {
    /// The exports, resolved on first use and kept; `Err` names what is missing, which is the
    /// probe's reason on a build without the API.
    pub(crate) fn load() -> Result<Api, String> {
        static API: std::sync::OnceLock<Result<Api, String>> = std::sync::OnceLock::new();
        API.get_or_init(Self::resolve).clone()
    }

    fn resolve() -> Result<Api, String> {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let name: Vec<u16> = "processmodel.dll\0".encode_utf16().collect();
        // SAFETY: the name is NUL-terminated; the search flag confines the lookup to System32,
        // so no module of that name on the path is taken for the OS's.
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(format!(
                "processmodel.dll is not loadable ({})",
                std::io::Error::last_os_error()
            ));
        }
        let export = |symbol: &core::ffi::CStr| -> Result<usize, String> {
            // SAFETY: the module is loaded for the process's lifetime and the name is
            // NUL-terminated.
            unsafe { GetProcAddress(module, symbol.as_ptr().cast()) }
                .map(|function| function as usize)
                .ok_or_else(|| {
                    format!(
                        "processmodel.dll has no {}: this Windows build lacks the process \
                         security environment API",
                        symbol.to_string_lossy()
                    )
                })
        };
        let create = export(c"CreateProcessSecurityEnvironment")?;
        let close = export(c"CloseProcessSecurityEnvironment")?;
        let query = export(c"QueryProcessSecurityEnvironmentSupport")?;
        let version = export(c"IsProcessSecurityEnvironmentVersionSupported")?;
        // SAFETY: the four exports have these signatures on every build that has them, as mxc's
        // bindings state and the spike measured.
        Ok(unsafe {
            Api {
                create: std::mem::transmute::<usize, CreateFn>(create),
                close: std::mem::transmute::<usize, CloseFn>(close),
                query: std::mem::transmute::<usize, QueryFn>(query),
                version: std::mem::transmute::<usize, VersionFn>(version),
            }
        })
    }

    /// The schema minor the OS supports under [`SCHEMA_MAJOR`], or the reason it supports none.
    pub(crate) fn supported_minor(&self) -> Result<u16, String> {
        let mut available = 0u8;
        let mut minor = 0u32;
        // SAFETY: both out-parameters are live for the call.
        let result =
            unsafe { (self.version)(u32::from(SCHEMA_MAJOR), &raw mut available, &raw mut minor) };
        if result < 0 {
            return Err(format!(
                "IsProcessSecurityEnvironmentVersionSupported failed: 0x{result:08x}"
            ));
        }
        if available == 0 {
            return Err(format!(
                "schema {SCHEMA_MAJOR}.x is not supported on this build"
            ));
        }
        Ok(minor as u16)
    }

    /// `QueryProcessSecurityEnvironmentSupport`'s flags, or the reason they could not be read.
    pub(crate) fn support_flags(&self) -> Result<u64, String> {
        let mut flags = 0u64;
        // SAFETY: the out-parameter is live for the call.
        let result = unsafe { (self.query)(&raw mut flags) };
        if result < 0 {
            return Err(format!(
                "QueryProcessSecurityEnvironmentSupport failed: 0x{result:08x}"
            ));
        }
        Ok(flags)
    }
}

/// One process security environment, created from a policy and closed on drop. One per command,
/// as Bubblewrap's private `/tmp` is per command: a sub-agent's scope differs from its parent's,
/// and the OS removes the environment's redirected temp space on close.
#[cfg(windows)]
pub(crate) struct Environment {
    api: Api,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: the handle is an opaque kernel object usable from any thread, as every other handle the
// spawn keeps is; the child that holds it is reaped from a tokio task.
#[cfg(windows)]
unsafe impl Send for Environment {}
#[cfg(windows)]
unsafe impl Sync for Environment {}

#[cfg(windows)]
impl Environment {
    /// Create the environment `policy` describes. The roots are named in the error because the
    /// API reports an `HRESULT` alone, and a root it refuses (a drive it cannot grant) is the
    /// likeliest cause.
    pub(crate) fn create(api: Api, policy: &Policy) -> std::io::Result<Self> {
        let spec = encode(policy);
        let mut handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        // SAFETY: the spec buffer is live for the call with its exact length; the out-parameter
        // is live too; flags are none.
        let result =
            unsafe { (api.create)(spec.as_ptr().cast(), spec.len() as u32, 0, &raw mut handle) };
        if result < 0 || handle.is_null() {
            return Err(std::io::Error::other(format!(
                "CreateProcessSecurityEnvironment failed with 0x{result:08x} (read-only {}; \
                 read-write {}; denied {})",
                policy.read_only.join(", "),
                policy.read_write.join(", "),
                policy.deny.join(", ")
            )));
        }
        Ok(Self { api, handle })
    }

    /// The handle the spawn's security-environment attribute names.
    pub(crate) fn handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.handle
    }
}

#[cfg(windows)]
impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful create and is closed exactly once, here.
        unsafe { (self.api.close)(self.handle) };
    }
}

/// Probe the backend: the exports, schema 1.x with its minor, the deny flag, and one environment
/// created and closed, so a build that has the API but refuses a spec is found at startup rather
/// than at the first command. The window station is granted on the way, since a confined child
/// on a non-interactive one cannot load `user32` without it; a failed grant is warned about once
/// and does not refuse the backend, because `cmd` and Python still run and the warning says what
/// does not.
#[cfg(windows)]
pub(crate) fn probe() -> super::BackendProbe {
    use super::{BackendProbe, SandboxCapability};
    let missing = |reason: String| BackendProbe::Missing { reason };
    let api = match Api::load() {
        Ok(api) => api,
        Err(reason) => return missing(reason),
    };
    let minor = match api.supported_minor() {
        Ok(minor) => minor,
        Err(reason) => return missing(reason),
    };
    let support = match api.support_flags() {
        Ok(support) => support,
        Err(reason) => return missing(reason),
    };
    if support & SUPPORT_FILESYSTEM_DENY == 0 {
        return missing(format!(
            "this build does not honor fs_deny (support flags 0x{support:x}), so Meka's store \
             could not be hidden"
        ));
    }
    let smoke = policy_for(&PolicyInputs {
        version: (SCHEMA_MAJOR, minor),
        network: Network::None,
        writable: &[],
        readable: None,
        drive_roots: &[],
        private: &[],
        ui_restrictions: ui_restrictions_here(),
    });
    if let Err(error) = Environment::create(api, &smoke) {
        return missing(format!("an environment cannot be created: {error}"));
    }
    match ensure_window_station_access() {
        Ok(Some(name)) => tracing::debug!(
            "granted AppContainer access on window station '{name}', which is not the \
             interactive one"
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            "failed to grant AppContainer access on this session's window station ({error}); \
             under the AppContainer backend a command that loads user32, PowerShell included, \
             will fail to start"
        ),
    }
    tracing::debug!("AppContainer schema 1.{minor}, support flags 0x{support:x}");
    BackendProbe::Ok(SandboxCapability::AppContainer { minor })
}

/// Give ALL APPLICATION PACKAGES full access on this process's window station and desktop and
/// label both Low, as the interactive `WinSta0` is set up: a confined child on a service or SSH
/// session's window station cannot load `user32` otherwise and dies with
/// `STATUS_DLL_INIT_FAILED`, measured. The process owns its session's window station, so no
/// elevation is needed; `WinSta0` is never touched. Returns the station's name when a grant was
/// made, `None` on `WinSta0`.
#[cfg(windows)]
pub(crate) fn ensure_window_station_access() -> std::io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, LocalFree},
        Security::{
            ACL, ACL_REVISION, AddMandatoryAce,
            Authorization::{
                ConvertStringSidToSidW, EXPLICIT_ACCESS_W, GetSecurityInfo, SE_WINDOW_OBJECT,
                SET_ACCESS, SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_GROUP, TRUSTEE_IS_SID,
                TRUSTEE_W,
            },
            DACL_SECURITY_INFORMATION, InitializeAcl, LABEL_SECURITY_INFORMATION, PSID,
        },
        System::{
            StationsAndDesktops::{
                CloseDesktop, CloseWindowStation, GetProcessWindowStation, GetThreadDesktop,
                GetUserObjectInformationW, OpenDesktopW, OpenWindowStationW, UOI_NAME,
            },
            Threading::GetCurrentThreadId,
        },
    };
    /// `READ_CONTROL | WRITE_DAC | WRITE_OWNER`: what rewriting the DACL and the label needs.
    const REWRITE_SECURITY: u32 = 0x0002_0000 | 0x0004_0000 | 0x0008_0000;
    /// The AppContainer side: a label ACE's inheritance is none here.
    const NO_INHERITANCE: u32 = 0;
    const ALL_APPLICATION_PACKAGES: &str = "S-1-15-2-1";
    const LOW_INTEGRITY_LABEL: &str = "S-1-16-4096";

    // SAFETY: both return the calling process's own objects; no preconditions.
    let winsta = unsafe { GetProcessWindowStation() };
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let user_object_name =
        |handle: windows_sys::Win32::Foundation::HANDLE| -> std::io::Result<String> {
            let mut buffer = [0u16; 256];
            let mut needed = 0u32;
            // SAFETY: the buffer and its byte length are live for the call.
            if unsafe {
                GetUserObjectInformationW(
                    handle,
                    UOI_NAME,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * 2) as u32,
                    &raw mut needed,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let length = buffer
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(buffer.len());
            Ok(String::from_utf16_lossy(
                buffer.get(..length).unwrap_or(&[]),
            ))
        };
    let winsta_name = user_object_name(winsta.cast())?;
    if !needs_window_station_grant(&winsta_name) {
        return Ok(None);
    }
    let desktop_name = user_object_name(desktop.cast())?;
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let sid = |text: &str| -> std::io::Result<super::windows::LocalFreeGuard> {
        let mut sid: PSID = std::ptr::null_mut();
        let text = wide(text);
        // SAFETY: the string is NUL-terminated and the out-parameter is live.
        if unsafe { ConvertStringSidToSidW(text.as_ptr(), &raw mut sid) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(super::windows::LocalFreeGuard(sid))
    };
    let packages = sid(ALL_APPLICATION_PACKAGES)?;
    let low = sid(LOW_INTEGRITY_LABEL)?;
    let winsta_wide = wide(&winsta_name);
    let desktop_wide = wide(&desktop_name);
    // SAFETY: the names are NUL-terminated; the handles are closed below. Each open's error is
    // read before the next call can replace it.
    let own_winsta = unsafe { OpenWindowStationW(winsta_wide.as_ptr(), 0, REWRITE_SECURITY) };
    let winsta_error = std::io::Error::last_os_error();
    let own_desktop = unsafe { OpenDesktopW(desktop_wide.as_ptr(), 0, 0, REWRITE_SECURITY) };
    let desktop_error = std::io::Error::last_os_error();
    // The first failure is the one reported; a later one on the other object adds nothing.
    let mut outcome: std::io::Result<()> = Ok(());
    let mut fail = |error: std::io::Error| {
        if outcome.is_ok() {
            outcome = Err(error);
        }
    };
    for (handle, open_error) in [
        (own_winsta.cast::<core::ffi::c_void>(), winsta_error),
        (own_desktop.cast(), desktop_error),
    ] {
        if handle.is_null() {
            fail(open_error);
            continue;
        }
        let mut old_dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: the out-parameters are live; the descriptor is freed below.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut old_dacl,
                std::ptr::null_mut(),
                &raw mut descriptor,
            )
        };
        if status != 0 {
            fail(std::io::Error::from_raw_os_error(status as i32));
            continue;
        }
        // SAFETY: an all-zero entry with its fields set below is a complete one.
        let mut access: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
        access.grfAccessPermissions = GENERIC_ALL;
        access.grfAccessMode = SET_ACCESS;
        access.grfInheritance = NO_INHERITANCE;
        access.Trustee = TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_GROUP,
            ptstrName: packages.0.cast(),
        };
        let mut new_dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: one entry, the old DACL from the call above, a live out-parameter.
        let status = unsafe { SetEntriesInAclW(1, &raw const access, old_dacl, &raw mut new_dacl) };
        if status == 0 {
            // SAFETY: the new DACL is complete and the object handle carries WRITE_DAC.
            let status = unsafe {
                SetSecurityInfo(
                    handle,
                    SE_WINDOW_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    new_dacl,
                    std::ptr::null_mut(),
                )
            };
            if status != 0 {
                fail(std::io::Error::from_raw_os_error(status as i32));
            }
            // SAFETY: allocated by SetEntriesInAclW, released once.
            unsafe { LocalFree(new_dacl.cast()) };
        } else {
            fail(std::io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: allocated by GetSecurityInfo, released once.
        unsafe { LocalFree(descriptor) };

        // `u64` cells so the buffer is aligned for the ACL header and the ACE's mask.
        let mut label = [0u64; 32];
        let label_acl = label.as_mut_ptr().cast::<ACL>();
        let label_bytes = std::mem::size_of_val(&label) as u32;
        // SAFETY: the buffer is live and its size is passed; one mandatory ACE fits.
        if unsafe { InitializeAcl(label_acl, label_bytes, ACL_REVISION) } == 0
            || unsafe { AddMandatoryAce(label_acl, ACL_REVISION, 0, 0, low.0) } == 0
        {
            fail(std::io::Error::last_os_error());
            continue;
        }
        // SAFETY: the label ACL is complete and the handle carries WRITE_OWNER for the label.
        let status = unsafe {
            SetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                LABEL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                label_acl,
            )
        };
        if status != 0 {
            fail(std::io::Error::from_raw_os_error(status as i32));
        }
    }
    // SAFETY: opened above; a null handle is skipped by the loop and not closed. The SIDs are
    // freed by their guards.
    unsafe {
        if !own_winsta.is_null() {
            CloseWindowStation(own_winsta);
        }
        if !own_desktop.is_null() {
            CloseDesktop(own_desktop);
        }
    }
    drop((packages, low));
    outcome.map(|()| Some(winsta_name))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod windows_tests;
