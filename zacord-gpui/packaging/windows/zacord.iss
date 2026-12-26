; Bộ cài Windows của Zacord (Inno Setup 6). Gọi từ packaging/build-windows.sh:
;   iscc /DAppVersion=0.3.0 /DStageDir=<thư mục chứa exe> /DOutDir=<dist> zacord.iss
; Cài cho người dùng hiện tại (không cần quyền admin), tạo lối tắt Start Menu + màn hình nền.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{6B1E4C2A-5A7D-4C11-9A55-2F0D6C3B7A10}
AppName=Zacord
AppVersion={#AppVersion}
AppVerName=Zacord {#AppVersion}
AppPublisher=Zacord
DefaultDirName={localappdata}\Programs\Zacord
DefaultGroupName=Zacord
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir={#OutDir}
OutputBaseFilename=Zacord-{#AppVersion}-windows-x64-setup
SetupIconFile={#StageDir}\zacord.ico
UninstallDisplayIcon={app}\Zacord.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Nâng cấp khi app đang chạy → đóng app (và zca-server, locord-server, telecord-server) trước khi ghi đè.
CloseApplications=force

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#StageDir}\Zacord.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\zca-server.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\locord-server.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\telecord-server.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\zacord.ico"; DestDir: "{app}"; Flags: ignoreversion
; Công cụ đi kèm (mpv, pdftoppm + DLL, 7-Zip) — Zacord.exe tự thêm {app}\tools vào PATH.
Source: "{#StageDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
; AppUserModelID: thông báo Windows (toast) hiện tên + icon Zacord — khớp AUMID trong src/desktop_notify.rs.
Name: "{autoprograms}\Zacord"; Filename: "{app}\Zacord.exe"; IconFilename: "{app}\zacord.ico"; AppUserModelID: "Zacord.Zacord"
Name: "{autodesktop}\Zacord"; Filename: "{app}\Zacord.exe"; IconFilename: "{app}\zacord.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\Zacord.exe"; Description: "{cm:LaunchProgram,Zacord}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; Tắt zca-server còn chạy để gỡ được file.
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM zca-server.exe"; Flags: runhidden; RunOnceId: "KillServer"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM locord-server.exe"; Flags: runhidden; RunOnceId: "KillLotusServer"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM telecord-server.exe"; Flags: runhidden; RunOnceId: "KillTelegramServer"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM mpv.exe"; Flags: runhidden; RunOnceId: "KillMpv"
