//! Per-launch AppContainer capabilities and creation-time Job Object assignment.
#[path = "windows/edits.rs"]
mod edits;
use super::Launch;
use super::pipeline::{Plan, text};
pub(super) use super::staging::prepare;
use crate::windows::{Local, check, status, system, wide};
use base64::{Engine, engine::general_purpose::STANDARD};
pub(super) use edits::Edits;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, Isolation::*, *},
    Storage::FileSystem::*,
    System::{JobObjects::*, SystemServices::SE_GROUP_ENABLED, Threading::*},
};

pub(super) fn probe() -> io::Result<Launch> {
    let exe = system()?.join("WindowsPowerShell/v1.0/powershell.exe");
    let script = r#"
$ErrorActionPreference='Stop'
$p=[IO.Path]::Combine($env:CADRE_WORK,[IO.Path]::GetRandomFileName())
$w='false'
try { [IO.File]::Open($p,'CreateNew','Write').Dispose(); $w='true' } catch [UnauthorizedAccessException] {}
if ($w -eq 'true') { [IO.File]::Delete($p) }
$p=[IO.Path]::Combine($env:CADRE_INPUTS,'protected')
try { [IO.File]::Open($p,'CreateNew','Write').Dispose(); exit 1 } catch [UnauthorizedAccessException] {}
$s=[Net.Sockets.Socket]::new('InterNetwork','Stream','Tcp')
try { $s.Connect('192.0.2.1',443); exit 2 } catch [Net.Sockets.SocketException] {
  if ($_.Exception.SocketErrorCode -ne 'AccessDenied') { exit 3 }
}
[Console]::Write('{"workspaceWritable":'+$w+',"protectedWriteDenied":true,"networkDenied":true}')
"#;
    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    Ok(Launch::new(
        text(&exe)?,
        [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encoded,
        ],
    ))
}

pub(super) fn temporary() -> io::Result<TempDir> {
    let directory = tempfile::tempdir_in(crate::windows::local(
        &std::env::temp_dir().canonicalize()?,
    )?)?;
    crate::windows::private(&crate::windows::open(directory.path())?)?;
    Ok(directory)
}

pub(super) fn runtime_paths() -> io::Result<[PathBuf; 1]> {
    Ok([system()?])
}

pub(super) struct Child {
    process: OwnedHandle,
    pub(super) stdin: Option<ChildStdin>,
    pub(super) stdout: Option<ChildStdout>,
    pub(super) stderr: Option<ChildStderr>,
}

impl Child {
    pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // SAFETY: the process handle remains owned through both calls.
        unsafe {
            match WaitForSingleObject(process, 0) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(GetExitCodeProcess(process, &mut code))?;
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    pub(super) async fn wait(&self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn hresult(code: i32) -> io::Result<()> {
    if code < 0 {
        Err(io::Error::from_raw_os_error(code))
    } else {
        Ok(())
    }
}

struct Profile(Vec<u16>);

impl Profile {
    fn delete(&mut self) -> io::Result<()> {
        if !self.0.is_empty() {
            // SAFETY: the original profile name is NUL-terminated.
            hresult(unsafe { DeleteAppContainerProfile(self.0.as_ptr()) })?;
            self.0.clear();
        }
        Ok(())
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = self.delete();
    }
}

type Sid = [u32; 17];

pub(super) struct Guard {
    job: OwnedHandle,
    profile: Profile,
    sid: Sid,
    online: bool,
}

impl Guard {
    pub(super) fn new(plan: &Plan, base: &Path, work: &Path) -> io::Result<Self> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let name = wide(format!("Cadre.{:032x}", u128::from_le_bytes(random)));
        let mut raw = null_mut();
        let mut sid = Sid::default();
        // SAFETY: all pointers reference valid local storage. Copy the allocated
        // profile SID into aligned owned memory before releasing the original.
        let (job, profile) = unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            check(SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ))?;
            hresult(CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                null(),
                0,
                &mut raw,
            ))?;
            let profile = Profile(name);
            let copied = check(CopySid(SECURITY_MAX_SID_SIZE, sid.as_mut_ptr().cast(), raw));
            FreeSid(raw);
            copied?;
            (job, profile)
        };
        let mut guard = Self {
            job,
            profile,
            sid,
            online: plan.network,
        };
        guard.grant(base, false)?;
        let git = work.join(".git");
        if git.try_exists()? {
            // Keep the read-only ACL even when work receives inheritable write access.
            let name = wide(git);
            let mut descriptor = Local::default();
            let mut acl = null_mut();
            // SAFETY: the ACL is owned by the descriptor until the update completes.
            unsafe {
                status(GetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    &mut acl,
                    null_mut(),
                    &mut descriptor.0,
                ))?;
                if acl.is_null() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                status(SetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null_mut(),
                ))?;
            }
        }
        guard.grant(&base.join("home"), true)?;
        guard.grant(&base.join("tmp"), true)?;
        if plan.scratch || plan.writable {
            guard.grant(work, true)?;
        }
        for socket in &plan.sockets {
            guard.grant(socket.directory.path(), plan.server)?;
            if !plan.server {
                // Winsock requires write access to connect. Grant it only on
                // the verified AF_UNIX endpoint, never on its parent directory.
                let endpoint = socket
                    .open_endpoint(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)?
                    .ok_or(io::ErrorKind::PermissionDenied)?;
                guard.allow_connect(&endpoint)?;
            }
        }
        Ok(guard)
    }

    fn allow_connect(&mut self, endpoint: &std::fs::File) -> io::Result<()> {
        let mut descriptor = Local::default();
        let mut updated = Local::default();
        let mut acl = null_mut();
        let mut entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            grfAccessMode: GRANT_ACCESS,
            ..Default::default()
        };
        // SAFETY: use the same open, tag-checked handle throughout. The old
        // descriptor, new ACL and profile SID live through SetSecurityInfo.
        unsafe {
            status(GetSecurityInfo(
                endpoint.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor.0,
            ))?;
            if acl.is_null() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            BuildTrusteeWithSidW(&mut entry.Trustee, self.sid.as_mut_ptr().cast());
            status(SetEntriesInAclW(
                1,
                &entry,
                acl,
                (&raw mut updated.0).cast(),
            ))?;
            status(SetSecurityInfo(
                endpoint.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                updated.0.cast(),
                null_mut(),
            ))
        }
    }

    // ACLs and low integrity labels are applied only to disposable staging
    // directories. Never relabel the host checkout, logs or authorized tools.
    fn grant(&mut self, directory: &Path, writable: bool) -> io::Result<()> {
        let name = wide(directory);
        let mut descriptor = Local::default();
        let mut updated = Local::default();
        let mut label = Local::default();
        let mut acl = null_mut();
        let mut sacl = null_mut();
        let mut entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ
                | FILE_GENERIC_EXECUTE
                | if writable {
                    FILE_GENERIC_WRITE | DELETE
                } else {
                    0
                },
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            ..Default::default()
        };
        let mut info = DACL_SECURITY_INFORMATION;
        // SAFETY: the descriptor and SID outlive the ACL update. Every returned
        // descriptor or allocated ACL is released by Local, including on error.
        unsafe {
            status(GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                info,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor.0,
            ))?;
            BuildTrusteeWithSidW(&mut entry.Trustee, self.sid.as_mut_ptr().cast());
            status(SetEntriesInAclW(
                1,
                &entry,
                acl,
                (&raw mut updated.0).cast(),
            ))?;
            if writable {
                let mut present = 0;
                let mut defaulted = 0;
                check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide("S:(ML;OICI;NW;;;LW)").as_ptr(),
                    SDDL_REVISION_1,
                    &mut label.0,
                    null_mut(),
                ))?;
                check(GetSecurityDescriptorSacl(
                    label.0,
                    &mut present,
                    &mut sacl,
                    &mut defaulted,
                ))?;
                if present == 0 || sacl.is_null() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                info |= LABEL_SECURITY_INFORMATION;
            }
            status(SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                info,
                null_mut(),
                null_mut(),
                updated.0.cast(),
                sacl,
            ))
        }
    }

    pub(super) fn launch(mut self, mut plan: Plan, work: &Path) -> io::Result<(Self, Child, u32)> {
        let mut command = quote(text(&plan.program)?);
        for arg in &plan.args {
            command.push(' ');
            command.push_str(&quote(arg));
        }
        let env = environment(&mut plan)?;
        let (input, stdin) = io::pipe()?;
        let (stdout, output) = io::pipe()?;
        let (stderr, error) = io::pipe()?;
        let handles = [
            input.as_raw_handle(),
            output.as_raw_handle(),
            error.as_raw_handle(),
        ];
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = handles;
        let mut info = PROCESS_INFORMATION::default();
        let mut ids = [Sid::default(); 2];
        let mut caps = [SID_AND_ATTRIBUTES::default(); 2];
        let mut security = SECURITY_CAPABILITIES {
            AppContainerSid: self.sid.as_mut_ptr().cast(),
            ..Default::default()
        };
        // SAFETY: attributes borrow the job, SID buffers and pipe handles until
        // CreateProcessW returns. No user code runs outside the job or container.
        unsafe {
            if self.online {
                for (index, kind) in [
                    WinCapabilityInternetClientServerSid,
                    WinCapabilityPrivateNetworkClientServerSid,
                ]
                .into_iter()
                .enumerate()
                {
                    let mut size = SECURITY_MAX_SID_SIZE;
                    let sid = ids[index].as_mut_ptr().cast();
                    check(CreateWellKnownSid(kind, null_mut(), sid, &mut size))?;
                    caps[index] = SID_AND_ATTRIBUTES {
                        Sid: sid,
                        Attributes: SE_GROUP_ENABLED as u32,
                    };
                }
                security.Capabilities = caps.as_mut_ptr();
                security.CapabilityCount = caps.len() as u32;
            }
            for handle in handles {
                check(SetHandleInformation(
                    handle,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))?;
            }
            let job = self.job.as_raw_handle();
            let mut bytes = 0;
            InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut bytes);
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let list = storage.as_mut_ptr().cast();
            check(InitializeProcThreadAttributeList(list, 3, 0, &mut bytes))?;
            startup.lpAttributeList = list;
            let result = (|| {
                for (attr, value, size) in [
                    (
                        PROC_THREAD_ATTRIBUTE_JOB_LIST,
                        (&raw const job).cast(),
                        size_of_val(&job),
                    ),
                    (
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                        (&raw const security).cast(),
                        size_of_val(&security),
                    ),
                    (
                        PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                        handles.as_ptr().cast(),
                        size_of_val(&handles),
                    ),
                ] {
                    check(UpdateProcThreadAttribute(
                        list,
                        0,
                        attr as usize,
                        value,
                        size,
                        null_mut(),
                        null(),
                    ))?;
                }
                check(CreateProcessW(
                    wide(&plan.program).as_ptr(),
                    wide(command).as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                    env.as_ptr().cast(),
                    wide(work).as_ptr(),
                    &startup.StartupInfo,
                    &mut info,
                ))
            })();
            DeleteProcThreadAttributeList(list);
            result?;
            drop(OwnedHandle::from_raw_handle(info.hThread));
        }
        let child = Child {
            // SAFETY: CreateProcessW succeeded, transferring a unique handle.
            process: unsafe { OwnedHandle::from_raw_handle(info.hProcess) },
            stdin: if plan.interactive {
                Some(ChildStdin::from_std(OwnedHandle::from(stdin).into())?)
            } else {
                None
            },
            stdout: Some(ChildStdout::from_std(OwnedHandle::from(stdout).into())?),
            stderr: Some(ChildStderr::from_std(OwnedHandle::from(stderr).into())?),
        };
        Ok((self, child, info.dwProcessId))
    }

    pub(super) async fn stop(
        &mut self,
        child: &mut Child,
        stage: &mut &'static str,
    ) -> io::Result<Option<i32>> {
        // SAFETY: the job stays owned until every member has exited.
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        *stage = "waitChild";
        let code = child.wait().await?.code();
        *stage = "waitJob";
        loop {
            let mut stats = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: stats is a writable buffer for the selected query class.
            check(unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&raw mut stats).cast(),
                    size_of_val(&stats) as u32,
                    null_mut(),
                )
            })?;
            if stats.ActiveProcesses == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        *stage = "deleteProfile";
        self.profile.delete()?;
        Ok(code)
    }
}

fn environment(plan: &mut Plan) -> io::Result<Vec<u16>> {
    let mut env = std::mem::take(&mut plan.environment);
    let system = system()?;
    let root = text(system.parent().unwrap())?;
    for name in ["SYSTEMROOT", "WINDIR"] {
        env.insert(name.into(), root.to_owned());
    }
    env.insert("COMSPEC".into(), text(&system.join("cmd.exe"))?.to_owned());
    for name in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        env.insert(name.into(), env["HOME"].clone());
    }
    for name in ["TEMP", "TMP"] {
        env.insert(name.into(), env["TMPDIR"].clone());
    }
    let mut pairs: Vec<_> = env
        .into_iter()
        .map(|(k, v)| (k.to_uppercase(), v))
        .collect();
    pairs.sort();
    if pairs.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(pairs
        .into_iter()
        .flat_map(|(k, v)| wide(format!("{k}={v}")))
        .chain([0])
        .collect())
}

// Escape quotes and double trailing backslashes according to the CRT grammar.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.into();
    }
    let mut out = String::from("\"");
    let mut pending = 0;
    for c in arg.chars() {
        if c == '\\' {
            pending += 1;
            continue;
        }
        out.extend(std::iter::repeat_n(
            '\\',
            if c == '"' { pending * 2 + 1 } else { pending },
        ));
        out.push(c);
        pending = 0;
    }
    out.extend(std::iter::repeat_n('\\', pending * 2));
    out.push('"');
    out
}
