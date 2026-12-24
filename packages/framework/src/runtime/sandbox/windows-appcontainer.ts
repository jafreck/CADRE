/**
 * Windows AppContainer + Job Object confinement launcher.
 *
 * Uses Windows' built-in .NET Framework `csc.exe` (C# 5 compatible) to compile
 * a small zero-dependency launcher executable into a content-addressed cache
 * directory on first use. No prebuilt binaries are shipped in the package.
 *
 * @module runtime/sandbox/windows-appcontainer
 */

import { createHash, randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import { access, mkdir, rename, rm, stat, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { SandboxUnavailableError, type SandboxLoopbackListener } from './types.js';

export const WINDOWS_LOOPBACK_HANDLES_ENV = 'CADRE_LOOPBACK_HANDLES';
export const WINDOWS_LOOPBACK_PORTS_ENV = 'CADRE_LOOPBACK_PORTS';

export interface WindowsAppContainerConfig {
  readonly profileName: string;
  readonly executable: string;
  readonly args: readonly string[];
  readonly cwd: string;
  readonly env: Readonly<Record<string, string>>;
  readonly readRoots: readonly string[];
  readonly writableRoots: readonly string[];
  readonly denyWriteRoots: readonly string[];
  readonly online: boolean;
  readonly loopbackListeners: readonly SandboxLoopbackListener[];
}

function b64(value: string): string {
  return Buffer.from(value, 'utf8').toString('base64');
}

/**
 * Serialize launcher configuration into a line-based base64 directive format
 * so the C# launcher needs zero external JSON libraries or shell escaping.
 */
export function serializeWindowsLauncherConfig(config: WindowsAppContainerConfig): string {
  const lines: string[] = [
    `PROFILE ${b64(config.profileName)}`,
    `EXE ${b64(config.executable)}`,
    `CWD ${b64(config.cwd)}`,
    `ONLINE ${config.online ? '1' : '0'}`,
  ];
  for (const arg of config.args) {
    lines.push(`ARG ${b64(arg)}`);
  }
  for (const [key, value] of Object.entries(config.env)) {
    lines.push(`ENV ${b64(key)} ${b64(value)}`);
  }
  for (const root of config.readRoots) {
    lines.push(`READ ${b64(root)}`);
  }
  for (const root of config.writableRoots) {
    lines.push(`WRITE ${b64(root)}`);
  }
  for (const root of config.denyWriteRoots) {
    lines.push(`DENY ${b64(root)}`);
  }
  for (const listener of config.loopbackListeners) {
    lines.push(`LISTENER ${b64(listener.name)}`);
  }
  return `${lines.join('\n')}\n`;
}

/**
 * Return standard Windows system roots that already grant read/execute to
 * ALL APPLICATION PACKAGES (S-1-15-2-1) and must never have their ACLs mutated.
 */
export function windowsProtectedSystemRoots(
  env: Readonly<Record<string, string | undefined>> = process.env,
): string[] {
  const candidates = [
    env['SystemRoot'] ?? env['WINDIR'] ?? 'C:\\Windows',
    env['ProgramFiles'] ?? 'C:\\Program Files',
    env['ProgramFiles(x86)'] ?? 'C:\\Program Files (x86)',
    env['CommonProgramFiles'] ?? 'C:\\Program Files\\Common Files',
    env['CommonProgramFiles(x86)'] ?? 'C:\\Program Files (x86)\\Common Files',
    env['ProgramData'] ?? 'C:\\ProgramData',
  ];
  return [...new Set(candidates.filter((p): p is string => Boolean(p)).map((p) => p.replace(/[/\\]+$/, '')))];
}

/**
 * Returns true if `targetPath` is equal to or inside a Windows OS system root
 * whose ACLs should not be modified by the sandbox launcher.
 */
export function isWindowsSystemRoot(
  targetPath: string,
  env: Readonly<Record<string, string | undefined>> = process.env,
): boolean {
  const lower = targetPath.toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
  for (const root of windowsProtectedSystemRoots(env)) {
    const normalizedRoot = root.toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
    if (lower === normalizedRoot || lower.startsWith(`${normalizedRoot}\\`)) {
      return true;
    }
  }
  return false;
}

/**
 * Locate the built-in .NET Framework `csc.exe` compiler on Windows.
 */
export async function findWindowsCscCompiler(
  env: Readonly<Record<string, string | undefined>> = process.env,
): Promise<string> {
  const systemRoot = env['SystemRoot'] ?? env['WINDIR'] ?? 'C:\\Windows';
  const candidates = [
    join(systemRoot, 'Microsoft.NET', 'Framework64', 'v4.0.30319', 'csc.exe'),
    join(systemRoot, 'Microsoft.NET', 'Framework', 'v4.0.30319', 'csc.exe'),
  ];
  for (const candidate of candidates) {
    try {
      await access(candidate, constants.R_OK);
      if ((await stat(candidate)).isFile()) {
        return candidate;
      }
    } catch {
      // Try next Framework directory.
    }
  }
  throw new SandboxUnavailableError(
    'Windows confinement requires .NET Framework csc.exe (v4.0.30319) to compile the AppContainer launcher',
  );
}

/**
 * Build the C# 5 source for the Windows AppContainer + Job Object launcher.
 */
export const WINDOWS_APPCONTAINER_LAUNCHER_CS = String.raw`
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;

namespace CadreSandbox
{
    internal sealed class Config
    {
        public string ProfileName = "";
        public string Executable = "";
        public string Cwd = "";
        public bool Online = false;
        public List<string> Args = new List<string>();
        public Dictionary<string, string> Env = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        public List<string> ReadRoots = new List<string>();
        public List<string> WritableRoots = new List<string>();
        public List<string> DenyWriteRoots = new List<string>();
        public List<string> Listeners = new List<string>();
    }

    internal static class Native
    {
        public const uint EXTENDED_STARTUPINFO_PRESENT = 0x00080000;
        public const uint CREATE_UNICODE_ENVIRONMENT = 0x00000400;
        public const uint CREATE_SUSPENDED = 0x00000004;
        public const uint CREATE_NO_WINDOW = 0x08000000;
        public const uint STARTF_USESTDHANDLES = 0x00000100;
        public const int STD_INPUT_HANDLE = -10;
        public const int STD_OUTPUT_HANDLE = -11;
        public const int STD_ERROR_HANDLE = -12;
        public const uint HANDLE_FLAG_INHERIT = 0x00000001;
        public const uint DUPLICATE_SAME_ACCESS = 0x00000002;
        public const uint INFINITE = 0xFFFFFFFF;
        public const uint SE_GROUP_ENABLED = 0x00000004;
        public const int JobObjectExtendedLimitInformation = 9;
        public const uint JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000;
        public const int ERROR_ALREADY_EXISTS = unchecked((int)0x800700B7);

        public static readonly IntPtr PROC_THREAD_ATTRIBUTE_HANDLE_LIST = new IntPtr(0x00020002);
        public static readonly IntPtr PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES = new IntPtr(0x00020009);

        [StructLayout(LayoutKind.Sequential)]
        public struct SECURITY_CAPABILITIES
        {
            public IntPtr AppContainerSid;
            public IntPtr Capabilities;
            public uint CapabilityCount;
            public uint Reserved;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct SID_AND_ATTRIBUTES
        {
            public IntPtr Sid;
            public uint Attributes;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        public struct STARTUPINFO
        {
            public int cb;
            public string lpReserved;
            public string lpDesktop;
            public string lpTitle;
            public uint dwX;
            public uint dwY;
            public uint dwXSize;
            public uint dwYSize;
            public uint dwXCountChars;
            public uint dwYCountChars;
            public uint dwFillAttribute;
            public uint dwFlags;
            public ushort wShowWindow;
            public ushort cbReserved2;
            public IntPtr lpReserved2;
            public IntPtr hStdInput;
            public IntPtr hStdOutput;
            public IntPtr hStdError;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct STARTUPINFOEX
        {
            public STARTUPINFO StartupInfo;
            public IntPtr lpAttributeList;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct PROCESS_INFORMATION
        {
            public IntPtr hProcess;
            public IntPtr hThread;
            public uint dwProcessId;
            public uint dwThreadId;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct JOBOBJECT_BASIC_LIMIT_INFORMATION
        {
            public long PerProcessUserTimeLimit;
            public long PerJobUserTimeLimit;
            public uint LimitFlags;
            public UIntPtr MinimumWorkingSetSize;
            public UIntPtr MaximumWorkingSetSize;
            public uint ActiveProcessLimit;
            public UIntPtr Affinity;
            public uint PriorityClass;
            public uint SchedulingClass;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct IO_COUNTERS
        {
            public ulong ReadOperationCount;
            public ulong WriteOperationCount;
            public ulong OtherOperationCount;
            public ulong ReadTransferCount;
            public ulong WriteTransferCount;
            public ulong OtherTransferCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION
        {
            public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
            public IO_COUNTERS IoInfo;
            public UIntPtr ProcessMemoryLimit;
            public UIntPtr JobMemoryLimit;
            public UIntPtr PeakProcessMemoryUsed;
            public UIntPtr PeakJobMemoryUsed;
        }

        [DllImport("userenv.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern int CreateAppContainerProfile(
            string pszAppContainerName,
            string pszDisplayName,
            string pszDescription,
            IntPtr pCapabilities,
            uint dwCapabilityCount,
            out IntPtr ppSidAppContainerSid);

        [DllImport("userenv.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern int DeriveAppContainerSidFromAppContainerName(
            string pszAppContainerName,
            out IntPtr ppsidAppContainerSid);

        [DllImport("userenv.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern int DeleteAppContainerProfile(string pszAppContainerName);

        [DllImport("advapi32.dll", SetLastError = true)]
        public static extern IntPtr FreeSid(IntPtr pSid);

        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool ConvertStringSidToSidW(string StringSid, out IntPtr Sid);

        [DllImport("advapi32.dll", SetLastError = true)]
        public static extern uint GetLengthSid(IntPtr pSid);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern IntPtr LocalFree(IntPtr hMem);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern IntPtr GetCurrentProcess();

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern IntPtr GetStdHandle(int nStdHandle);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DuplicateHandle(
            IntPtr hSourceProcessHandle,
            IntPtr hSourceHandle,
            IntPtr hTargetProcessHandle,
            out IntPtr lpTargetHandle,
            uint dwDesiredAccess,
            bool bInheritHandle,
            uint dwOptions);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool CloseHandle(IntPtr hObject);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern IntPtr CreateJobObjectW(IntPtr lpJobAttributes, string lpName);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool SetInformationJobObject(
            IntPtr hJob,
            int JobObjectInformationClass,
            IntPtr lpJobObjectInformation,
            uint cbJobObjectInformationLength);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProcess);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool InitializeProcThreadAttributeList(
            IntPtr lpAttributeList,
            int dwAttributeCount,
            int dwFlags,
            ref IntPtr lpSize);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool UpdateProcThreadAttribute(
            IntPtr lpAttributeList,
            uint dwFlags,
            IntPtr Attribute,
            IntPtr lpValue,
            IntPtr cbSize,
            IntPtr lpPreviousValue,
            IntPtr lpReturnSize);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern void DeleteProcThreadAttributeList(IntPtr lpAttributeList);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool CreateProcessW(
            string lpApplicationName,
            StringBuilder lpCommandLine,
            IntPtr lpProcessAttributes,
            IntPtr lpThreadAttributes,
            bool bInheritHandles,
            uint dwCreationFlags,
            IntPtr lpEnvironment,
            string lpCurrentDirectory,
            ref STARTUPINFOEX lpStartupInfo,
            out PROCESS_INFORMATION lpProcessInformation);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint ResumeThread(IntPtr hThread);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);
    }

    internal static class Program
    {
        private static string Decode(string value)
        {
            return Encoding.UTF8.GetString(Convert.FromBase64String(value));
        }

        private static Config ParseConfig(string path)
        {
            Config config = new Config();
            foreach (string rawLine in File.ReadAllLines(path, Encoding.UTF8))
            {
                string line = rawLine.Trim();
                if (line.Length == 0) continue;
                int firstSpace = line.IndexOf(' ');
                if (firstSpace <= 0) continue;
                string key = line.Substring(0, firstSpace);
                string rest = line.Substring(firstSpace + 1);
                if (key == "PROFILE") config.ProfileName = Decode(rest);
                else if (key == "EXE") config.Executable = Decode(rest);
                else if (key == "CWD") config.Cwd = Decode(rest);
                else if (key == "ONLINE") config.Online = rest == "1";
                else if (key == "ARG") config.Args.Add(Decode(rest));
                else if (key == "READ") config.ReadRoots.Add(Decode(rest));
                else if (key == "WRITE") config.WritableRoots.Add(Decode(rest));
                else if (key == "DENY") config.DenyWriteRoots.Add(Decode(rest));
                else if (key == "LISTENER") config.Listeners.Add(Decode(rest));
                else if (key == "ENV")
                {
                    int sep = rest.IndexOf(' ');
                    if (sep > 0)
                    {
                        config.Env[Decode(rest.Substring(0, sep))] = Decode(rest.Substring(sep + 1));
                    }
                }
            }
            return config;
        }

        private static string QuoteArg(string arg)
        {
            if (arg.Length > 0 && arg.IndexOfAny(new char[] { ' ', '\t', '\n', '\v', '"' }) == -1)
            {
                return arg;
            }
            StringBuilder sb = new StringBuilder();
            sb.Append('"');
            int backslashes = 0;
            foreach (char c in arg)
            {
                if (c == '\\')
                {
                    backslashes++;
                }
                else if (c == '"')
                {
                    sb.Append('\\', backslashes * 2 + 1);
                    sb.Append('"');
                    backslashes = 0;
                }
                else
                {
                    sb.Append('\\', backslashes);
                    backslashes = 0;
                    sb.Append(c);
                }
            }
            sb.Append('\\', backslashes * 2);
            sb.Append('"');
            return sb.ToString();
        }

        private static string ResolveExecutable(string executable, Dictionary<string, string> env)
        {
            if (Path.IsPathRooted(executable))
            {
                return executable;
            }
            string pathVar;
            if (!env.TryGetValue("PATH", out pathVar) || string.IsNullOrEmpty(pathVar))
            {
                pathVar = Environment.GetEnvironmentVariable("PATH") ?? "";
            }
            string pathextVar;
            if (!env.TryGetValue("PATHEXT", out pathextVar) || string.IsNullOrEmpty(pathextVar))
            {
                pathextVar = Environment.GetEnvironmentVariable("PATHEXT") ?? ".COM;.EXE;.BAT;.CMD";
            }
            string[] exts = pathextVar.Split(new char[] { ';' }, StringSplitOptions.RemoveEmptyEntries);
            bool hasExt = Path.HasExtension(executable);
            foreach (string dir in pathVar.Split(new char[] { ';' }, StringSplitOptions.RemoveEmptyEntries))
            {
                string trimmed = dir.Trim();
                if (trimmed.Length == 0) continue;
                if (hasExt)
                {
                    string direct = Path.Combine(trimmed, executable);
                    if (File.Exists(direct)) return direct;
                }
                foreach (string ext in exts)
                {
                    string candidate = Path.Combine(trimmed, executable + ext.Trim());
                    if (File.Exists(candidate)) return candidate;
                }
                string bare = Path.Combine(trimmed, executable);
                if (File.Exists(bare)) return bare;
            }
            return executable;
        }

        private static bool IsStrictlyInsideAny(string candidate, List<string> roots)
        {
            string norm = candidate.TrimEnd('\\', '/');
            foreach (string root in roots)
            {
                string r = root.TrimEnd('\\', '/') + "\\";
                if (norm.StartsWith(r, StringComparison.OrdinalIgnoreCase))
                {
                    return true;
                }
            }
            return false;
        }

        private static void ApplyAccessRule(
            string path,
            SecurityIdentifier sid,
            FileSystemRights dirRights,
            FileSystemRights fileRights,
            AccessControlType controlType,
            List<string> touched,
            Dictionary<string, string> savedSddl,
            bool required,
            bool insideWritable,
            bool preserveRead)
        {
            try
            {
                if (Directory.Exists(path))
                {
                    DirectoryInfo info = new DirectoryInfo(path);
                    DirectorySecurity sec = info.GetAccessControl(AccessControlSections.Access);
                    if (controlType == AccessControlType.Deny && insideWritable)
                    {
                        string key = "D:" + path;
                        if (!savedSddl.ContainsKey(key))
                        {
                            savedSddl[key] = sec.GetSecurityDescriptorSddlForm(AccessControlSections.Access);
                        }
                        if (!sec.AreAccessRulesProtected)
                        {
                            sec.SetAccessRuleProtection(true, true);
                            info.SetAccessControl(sec);
                            sec = info.GetAccessControl(AccessControlSections.Access);
                        }
                        sec.PurgeAccessRules(sid);
                        if (preserveRead)
                        {
                            sec.AddAccessRule(new FileSystemAccessRule(
                                sid,
                                FileSystemRights.ReadAndExecute | FileSystemRights.Synchronize,
                                InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit,
                                PropagationFlags.None,
                                AccessControlType.Allow));
                        }
                    }
                    FileSystemAccessRule rule = new FileSystemAccessRule(
                        sid,
                        dirRights,
                        InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit,
                        PropagationFlags.None,
                        controlType);
                    sec.AddAccessRule(rule);
                    info.SetAccessControl(sec);
                    touched.Add(path);
                }
                else if (File.Exists(path))
                {
                    FileInfo info = new FileInfo(path);
                    FileSecurity sec = info.GetAccessControl(AccessControlSections.Access);
                    if (controlType == AccessControlType.Deny && insideWritable)
                    {
                        string key = "F:" + path;
                        if (!savedSddl.ContainsKey(key))
                        {
                            savedSddl[key] = sec.GetSecurityDescriptorSddlForm(AccessControlSections.Access);
                        }
                        if (!sec.AreAccessRulesProtected)
                        {
                            sec.SetAccessRuleProtection(true, true);
                            info.SetAccessControl(sec);
                            sec = info.GetAccessControl(AccessControlSections.Access);
                        }
                        sec.PurgeAccessRules(sid);
                        if (preserveRead)
                        {
                            sec.AddAccessRule(new FileSystemAccessRule(
                                sid,
                                FileSystemRights.ReadAndExecute | FileSystemRights.Synchronize,
                                AccessControlType.Allow));
                        }
                    }
                    FileSystemAccessRule rule = new FileSystemAccessRule(sid, fileRights, controlType);
                    sec.AddAccessRule(rule);
                    info.SetAccessControl(sec);
                    touched.Add(path);
                    if (controlType == AccessControlType.Deny && insideWritable)
                    {
                        Console.Error.WriteLine("ACL_DIAG_FILE " + path + " sid=" + sid.Value + " sddl=" + info.GetAccessControl(AccessControlSections.Access).GetSecurityDescriptorSddlForm(AccessControlSections.Access));
                    }
                }
            }
            catch (Exception ex)
            {
                if (required)
                {
                    throw new InvalidOperationException("Failed to apply " + controlType + " ACL on " + path + ": " + ex.Message, ex);
                }
            }
        }

        private static void RevokeAccessRules(List<string> touched, Dictionary<string, string> savedSddl, SecurityIdentifier sid)
        {
            for (int i = touched.Count - 1; i >= 0; i--)
            {
                string path = touched[i];
                try
                {
                    if (Directory.Exists(path))
                    {
                        DirectoryInfo info = new DirectoryInfo(path);
                        DirectorySecurity sec = info.GetAccessControl(AccessControlSections.Access);
                        string sddl;
                        if (savedSddl.TryGetValue("D:" + path, out sddl))
                        {
                            sec.SetSecurityDescriptorSddlForm(sddl, AccessControlSections.Access);
                        }
                        else
                        {
                            sec.PurgeAccessRules(sid);
                        }
                        info.SetAccessControl(sec);
                    }
                    else if (File.Exists(path))
                    {
                        FileInfo info = new FileInfo(path);
                        FileSecurity sec = info.GetAccessControl(AccessControlSections.Access);
                        string sddl;
                        if (savedSddl.TryGetValue("F:" + path, out sddl))
                        {
                            sec.SetSecurityDescriptorSddlForm(sddl, AccessControlSections.Access);
                        }
                        else
                        {
                            sec.PurgeAccessRules(sid);
                        }
                        info.SetAccessControl(sec);
                    }
                }
                catch
                {
                    // Best-effort cleanup.
                }
            }
        }

        private static string JsonString(string value)
        {
            StringBuilder sb = new StringBuilder();
            sb.Append('"');
            foreach (char c in value)
            {
                if (c == '\\') sb.Append("\\\\");
                else if (c == '"') sb.Append("\\\"");
                else if (c == '\b') sb.Append("\\b");
                else if (c == '\f') sb.Append("\\f");
                else if (c == '\n') sb.Append("\\n");
                else if (c == '\r') sb.Append("\\r");
                else if (c == '\t') sb.Append("\\t");
                else if (c < 0x20) sb.AppendFormat("\\u{0:x4}", (int)c);
                else sb.Append(c);
            }
            sb.Append('"');
            return sb.ToString();
        }

        private static IntPtr BuildEnvironmentBlock(Dictionary<string, string> env)
        {
            List<string> keys = new List<string>(env.Keys);
            keys.Sort(StringComparer.OrdinalIgnoreCase);
            StringBuilder sb = new StringBuilder();
            foreach (string key in keys)
            {
                sb.Append(key);
                sb.Append('=');
                sb.Append(env[key] ?? "");
                sb.Append('\0');
            }
            sb.Append('\0');
            byte[] bytes = Encoding.Unicode.GetBytes(sb.ToString());
            IntPtr block = Marshal.AllocHGlobal(bytes.Length);
            Marshal.Copy(bytes, 0, block, bytes.Length);
            return block;
        }

        private static IntPtr DuplicateInheritable(IntPtr handle)
        {
            if (handle == IntPtr.Zero || handle == new IntPtr(-1))
            {
                return IntPtr.Zero;
            }
            IntPtr current = Native.GetCurrentProcess();
            IntPtr dup;
            if (!Native.DuplicateHandle(current, handle, current, out dup, 0, true, Native.DUPLICATE_SAME_ACCESS))
            {
                return IntPtr.Zero;
            }
            return dup;
        }

        private static int Main(string[] args)
        {
            if (args.Length != 1)
            {
                Console.Error.WriteLine("Usage: cadre-appcontainer <config-file>");
                return 2;
            }
            Config config = ParseConfig(args[0]);
            IntPtr appContainerSid = IntPtr.Zero;
            IntPtr internetSid = IntPtr.Zero;
            IntPtr capArrayPtr = IntPtr.Zero;
            IntPtr secCapPtr = IntPtr.Zero;
            IntPtr attrListPtr = IntPtr.Zero;
            IntPtr envBlock = IntPtr.Zero;
            IntPtr jobHandle = IntPtr.Zero;
            IntPtr dupIn = IntPtr.Zero;
            IntPtr dupOut = IntPtr.Zero;
            IntPtr dupErr = IntPtr.Zero;
            List<string> touchedPaths = new List<string>();
            Dictionary<string, string> savedSddl = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            List<Socket> listenerSockets = new List<Socket>();
            SecurityIdentifier managedSid = null;
            bool createdProfile = false;

            try
            {
                int hr = Native.CreateAppContainerProfile(
                    config.ProfileName,
                    "CADRE Sandbox",
                    "CADRE OS-confined execution profile",
                    IntPtr.Zero,
                    0,
                    out appContainerSid);
                if (hr == Native.ERROR_ALREADY_EXISTS)
                {
                    hr = Native.DeriveAppContainerSidFromAppContainerName(config.ProfileName, out appContainerSid);
                }
                else if (hr == 0)
                {
                    createdProfile = true;
                }
                if (hr != 0 || appContainerSid == IntPtr.Zero)
                {
                    throw new Win32Exception(hr, "CreateAppContainerProfile failed: 0x" + hr.ToString("X8"));
                }

                managedSid = new SecurityIdentifier(appContainerSid);
                FileSystemRights readRights = FileSystemRights.ReadAndExecute | FileSystemRights.Synchronize;
                FileSystemRights writeRights = FileSystemRights.Modify | FileSystemRights.ReadAndExecute | FileSystemRights.Synchronize;
                FileSystemRights denyFileRights = FileSystemRights.Write
                    | FileSystemRights.Delete
                    | FileSystemRights.ChangePermissions
                    | FileSystemRights.TakeOwnership;
                FileSystemRights denyDirRights = denyFileRights | FileSystemRights.DeleteSubdirectoriesAndFiles;

                foreach (string root in config.ReadRoots)
                {
                    ApplyAccessRule(root, managedSid, readRights, readRights, AccessControlType.Allow, touchedPaths, savedSddl, false, false, false);
                }
                foreach (string root in config.WritableRoots)
                {
                    ApplyAccessRule(root, managedSid, writeRights, writeRights, AccessControlType.Allow, touchedPaths, savedSddl, true, false, false);
                }
                foreach (string root in config.DenyWriteRoots)
                {
                    bool insideWritable = IsStrictlyInsideAny(root, config.WritableRoots);
                    bool preserveRead = insideWritable || IsStrictlyInsideAny(root, config.ReadRoots);
                    ApplyAccessRule(root, managedSid, denyDirRights, denyFileRights, AccessControlType.Deny, touchedPaths, savedSddl, true, insideWritable, preserveRead);
                }

                if (config.Listeners.Count > 0)
                {
                    StringBuilder portsJson = new StringBuilder("{");
                    StringBuilder handlesJson = new StringBuilder("{");
                    for (int i = 0; i < config.Listeners.Count; i++)
                    {
                        string name = config.Listeners[i];
                        Socket listener = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);
                        listener.Bind(new IPEndPoint(IPAddress.Loopback, 0));
                        listener.Listen(128);
                        Native.SetHandleInformation(listener.Handle, Native.HANDLE_FLAG_INHERIT, Native.HANDLE_FLAG_INHERIT);
                        listenerSockets.Add(listener);
                        int port = ((IPEndPoint)listener.LocalEndPoint).Port;
                        if (i > 0)
                        {
                            portsJson.Append(',');
                            handlesJson.Append(',');
                        }
                        portsJson.Append(JsonString(name)).Append(':').Append(port);
                        handlesJson.Append(JsonString(name)).Append(':').Append(listener.Handle.ToInt64());
                    }
                    portsJson.Append('}');
                    handlesJson.Append('}');
                    config.Env["LISTEN_FDS"] = config.Listeners.Count.ToString();
                    config.Env["LISTEN_FDNAMES"] = string.Join(":", config.Listeners.ToArray());
                    config.Env["CADRE_LOOPBACK_PORTS"] = portsJson.ToString();
                    config.Env["CADRE_LOOPBACK_HANDLES"] = handlesJson.ToString();
                }

                jobHandle = Native.CreateJobObjectW(IntPtr.Zero, null);
                if (jobHandle == IntPtr.Zero)
                {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateJobObjectW failed");
                }
                Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION jobInfo = new Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION();
                jobInfo.BasicLimitInformation.LimitFlags = Native.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                int jobInfoSize = Marshal.SizeOf(typeof(Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION));
                IntPtr jobInfoPtr = Marshal.AllocHGlobal(jobInfoSize);
                try
                {
                    Marshal.StructureToPtr(jobInfo, jobInfoPtr, false);
                    if (!Native.SetInformationJobObject(jobHandle, Native.JobObjectExtendedLimitInformation, jobInfoPtr, (uint)jobInfoSize))
                    {
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "SetInformationJobObject failed");
                    }
                }
                finally
                {
                    Marshal.FreeHGlobal(jobInfoPtr);
                }

                Native.SECURITY_CAPABILITIES secCap = new Native.SECURITY_CAPABILITIES();
                secCap.AppContainerSid = appContainerSid;
                if (config.Online)
                {
                    if (!Native.ConvertStringSidToSidW("S-1-15-3-1", out internetSid))
                    {
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "ConvertStringSidToSidW failed");
                    }
                    Native.SID_AND_ATTRIBUTES cap = new Native.SID_AND_ATTRIBUTES();
                    cap.Sid = internetSid;
                    cap.Attributes = Native.SE_GROUP_ENABLED;
                    capArrayPtr = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(Native.SID_AND_ATTRIBUTES)));
                    Marshal.StructureToPtr(cap, capArrayPtr, false);
                    secCap.Capabilities = capArrayPtr;
                    secCap.CapabilityCount = 1;
                }
                int secCapSize = Marshal.SizeOf(typeof(Native.SECURITY_CAPABILITIES));
                secCapPtr = Marshal.AllocHGlobal(secCapSize);
                Marshal.StructureToPtr(secCap, secCapPtr, false);

                dupIn = DuplicateInheritable(Native.GetStdHandle(Native.STD_INPUT_HANDLE));
                dupOut = DuplicateInheritable(Native.GetStdHandle(Native.STD_OUTPUT_HANDLE));
                dupErr = DuplicateInheritable(Native.GetStdHandle(Native.STD_ERROR_HANDLE));

                List<IntPtr> inheritHandles = new List<IntPtr>();
                if (dupIn != IntPtr.Zero) inheritHandles.Add(dupIn);
                if (dupOut != IntPtr.Zero) inheritHandles.Add(dupOut);
                if (dupErr != IntPtr.Zero) inheritHandles.Add(dupErr);
                foreach (Socket sock in listenerSockets) inheritHandles.Add(sock.Handle);

                int attrCount = inheritHandles.Count > 0 ? 2 : 1;
                IntPtr attrSize = IntPtr.Zero;
                Native.InitializeProcThreadAttributeList(IntPtr.Zero, attrCount, 0, ref attrSize);
                attrListPtr = Marshal.AllocHGlobal(attrSize);
                if (!Native.InitializeProcThreadAttributeList(attrListPtr, attrCount, 0, ref attrSize))
                {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "InitializeProcThreadAttributeList failed");
                }
                if (!Native.UpdateProcThreadAttribute(
                    attrListPtr,
                    0,
                    Native.PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                    secCapPtr,
                    new IntPtr(secCapSize),
                    IntPtr.Zero,
                    IntPtr.Zero))
                {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "UpdateProcThreadAttribute(SECURITY_CAPABILITIES) failed");
                }

                IntPtr handleListPtr = IntPtr.Zero;
                try
                {
                    if (inheritHandles.Count > 0)
                    {
                        handleListPtr = Marshal.AllocHGlobal(IntPtr.Size * inheritHandles.Count);
                        for (int i = 0; i < inheritHandles.Count; i++)
                        {
                            Marshal.WriteIntPtr(handleListPtr, i * IntPtr.Size, inheritHandles[i]);
                        }
                        if (!Native.UpdateProcThreadAttribute(
                            attrListPtr,
                            0,
                            Native.PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                            handleListPtr,
                            new IntPtr(IntPtr.Size * inheritHandles.Count),
                            IntPtr.Zero,
                            IntPtr.Zero))
                        {
                            throw new Win32Exception(Marshal.GetLastWin32Error(), "UpdateProcThreadAttribute(HANDLE_LIST) failed");
                        }
                    }

                    string resolvedExe = ResolveExecutable(config.Executable, config.Env);
                    StringBuilder cmdLine = new StringBuilder();
                    cmdLine.Append(QuoteArg(resolvedExe));
                    foreach (string arg in config.Args)
                    {
                        cmdLine.Append(' ');
                        cmdLine.Append(QuoteArg(arg));
                    }

                    envBlock = BuildEnvironmentBlock(config.Env);
                    Native.STARTUPINFOEX si = new Native.STARTUPINFOEX();
                    si.StartupInfo.cb = Marshal.SizeOf(typeof(Native.STARTUPINFOEX));
                    si.StartupInfo.dwFlags = Native.STARTF_USESTDHANDLES;
                    si.StartupInfo.hStdInput = dupIn;
                    si.StartupInfo.hStdOutput = dupOut;
                    si.StartupInfo.hStdError = dupErr;
                    si.lpAttributeList = attrListPtr;

                    Native.PROCESS_INFORMATION pi;
                    uint flags = Native.EXTENDED_STARTUPINFO_PRESENT
                        | Native.CREATE_UNICODE_ENVIRONMENT
                        | Native.CREATE_SUSPENDED
                        | Native.CREATE_NO_WINDOW;
                    if (!Native.CreateProcessW(
                        resolvedExe,
                        cmdLine,
                        IntPtr.Zero,
                        IntPtr.Zero,
                        inheritHandles.Count > 0,
                        flags,
                        envBlock,
                        config.Cwd,
                        ref si,
                        out pi))
                    {
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcessW failed for " + resolvedExe);
                    }

                    try
                    {
                        if (!Native.AssignProcessToJobObject(jobHandle, pi.hProcess))
                        {
                            int err = Marshal.GetLastWin32Error();
                            Native.TerminateProcess(pi.hProcess, 1);
                            throw new Win32Exception(err, "AssignProcessToJobObject failed");
                        }
                        if (Native.ResumeThread(pi.hThread) == 0xFFFFFFFF)
                        {
                            int err = Marshal.GetLastWin32Error();
                            Native.TerminateProcess(pi.hProcess, 1);
                            throw new Win32Exception(err, "ResumeThread failed");
                        }
                        foreach (Socket sock in listenerSockets) sock.Close();
                        listenerSockets.Clear();

                        Native.WaitForSingleObject(pi.hProcess, Native.INFINITE);
                        uint exitCode;
                        if (!Native.GetExitCodeProcess(pi.hProcess, out exitCode))
                        {
                            return 1;
                        }
                        return unchecked((int)exitCode);
                    }
                    finally
                    {
                        Native.CloseHandle(pi.hThread);
                        Native.CloseHandle(pi.hProcess);
                    }
                }
                finally
                {
                    if (handleListPtr != IntPtr.Zero) Marshal.FreeHGlobal(handleListPtr);
                }
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine(ex.Message);
                return 125;
            }
            finally
            {
                foreach (Socket sock in listenerSockets)
                {
                    try { sock.Close(); } catch { }
                }
                if (dupIn != IntPtr.Zero) Native.CloseHandle(dupIn);
                if (dupOut != IntPtr.Zero) Native.CloseHandle(dupOut);
                if (dupErr != IntPtr.Zero) Native.CloseHandle(dupErr);
                if (jobHandle != IntPtr.Zero) Native.CloseHandle(jobHandle);
                if (attrListPtr != IntPtr.Zero)
                {
                    Native.DeleteProcThreadAttributeList(attrListPtr);
                    Marshal.FreeHGlobal(attrListPtr);
                }
                if (envBlock != IntPtr.Zero) Marshal.FreeHGlobal(envBlock);
                if (secCapPtr != IntPtr.Zero) Marshal.FreeHGlobal(secCapPtr);
                if (capArrayPtr != IntPtr.Zero) Marshal.FreeHGlobal(capArrayPtr);
                if (internetSid != IntPtr.Zero) Native.LocalFree(internetSid);
                if (managedSid != null) RevokeAccessRules(touchedPaths, savedSddl, managedSid);
                if (createdProfile)
                {
                    try { Native.DeleteAppContainerProfile(config.ProfileName); } catch { }
                }
                if (appContainerSid != IntPtr.Zero) Native.FreeSid(appContainerSid);
            }
        }
    }
}
`;

const launcherSourceHash = createHash('sha256')
  .update(WINDOWS_APPCONTAINER_LAUNCHER_CS, 'utf8')
  .digest('hex')
  .slice(0, 16);

const compilePromises = new Map<string, Promise<string>>();

/**
 * Compile (if not already cached) and return the absolute path to the Windows
 * AppContainer launcher executable for the given cache directory.
 */
export async function ensureWindowsAppContainerLauncher(cacheDir: string): Promise<string> {
  const dir = resolve(cacheDir);
  const exePath = join(dir, `cadre-appcontainer-${launcherSourceHash}.exe`);
  try {
    if ((await stat(exePath)).isFile()) {
      return exePath;
    }
  } catch {
    // Compile below.
  }

  let pending = compilePromises.get(exePath);
  if (!pending) {
    pending = (async () => {
      const csc = await findWindowsCscCompiler();
      const { execFile } = await import('node:child_process');
      const execFileAsync = promisify(execFile);
      await mkdir(dir, { recursive: true });
      const nonce = randomUUID();
      const srcPath = join(dir, `cadre-appcontainer-${launcherSourceHash}-${nonce}.cs`);
      const tmpExe = join(dir, `cadre-appcontainer-${launcherSourceHash}-${nonce}.exe`);
      try {
        await writeFile(srcPath, WINDOWS_APPCONTAINER_LAUNCHER_CS, 'utf8');
        await execFileAsync(csc, ['/nologo', '/optimize+', '/target:exe', `/out:${tmpExe}`, srcPath], {
          timeout: 30_000,
          encoding: 'utf8',
        });
        try {
          await rename(tmpExe, exePath);
        } catch (renameErr) {
          if (!(await stat(exePath).then((s) => s.isFile(), () => false))) {
            throw renameErr;
          }
        }
        return exePath;
      } finally {
        await rm(srcPath, { force: true }).catch(() => undefined);
        await rm(tmpExe, { force: true }).catch(() => undefined);
      }
    })().finally(() => {
      compilePromises.delete(exePath);
    });
    compilePromises.set(exePath, pending);
  }
  return pending;
}
