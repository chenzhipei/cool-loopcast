; cool-loopcast 的安装包脚本（Inno Setup 6）。
; 发布工作流里这样调用：ISCC /DAppVersion=0.1.2 installer\loopcast.iss
; 产物在 installer\Output\ 下。本文件要保存成带 BOM 的 UTF-8，中文才不会乱码。

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{6B0E5C1E-6C0B-4F4E-9D3A-5A7C0C1E2F31}
AppName=cool-loopcast
AppVersion={#AppVersion}
AppPublisher=chenzhipei
AppPublisherURL=https://github.com/chenzhipei/cool-loopcast
AppSupportURL=https://github.com/chenzhipei/cool-loopcast/issues
; 只给当前用户安装，装在 %LOCALAPPDATA%\Programs 下，不需要管理员权限。
PrivilegesRequired=lowest
DefaultDirName={autopf}\cool-loopcast
DisableProgramGroupPage=yes
OutputBaseFilename=loopcast-{#AppVersion}-setup
SetupIconFile=loopcast.ico
UninstallDisplayIcon={app}\loopcast.ico
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Tasks]
Name: "autostart"; Description: "登录 Windows 后自动启动（Start when I sign in）"
Name: "desktopicon"; Description: "创建桌面快捷方式（Create a desktop shortcut）"; Flags: unchecked

[Files]
Source: "..\target\release\loopcast-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "loopcast.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\cool-loopcast"; Filename: "{app}\loopcast-tray.exe"; IconFilename: "{app}\loopcast.ico"
Name: "{autodesktop}\cool-loopcast"; Filename: "{app}\loopcast-tray.exe"; IconFilename: "{app}\loopcast.ico"; Tasks: desktopicon

[Registry]
; 和托盘菜单里的"开机自启"用的是同一个注册表值，两边互相认得。
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "loopcast"; ValueData: """{app}\loopcast-tray.exe"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\loopcast-tray.exe"; Description: "现在启动 cool-loopcast（Launch now）"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; 卸载前先让正在运行的程序退出，否则文件删不掉。
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im loopcast-tray.exe"; Flags: runhidden; RunOnceId: "StopLoopcast"

[Code]
// 升级安装时，旧版本可能正在运行，占着程序文件。先让它退出。
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im loopcast-tray.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Result := '';
end;
