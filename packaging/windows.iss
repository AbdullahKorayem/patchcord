; Makes Patchcord-windows-setup.exe. Run: ISCC /DVersion=1.3.0 /DExe=path\Patchcord.exe windows.iss
[Setup]
AppId={{6D0C6B0E-5A0F-4C36-9B53-7A2E4F1C8D21}
AppName=Patchcord
AppVersion={#Version}
AppVerName=Patchcord {#Version}
AppPublisher=Abdullah Korayem
AppPublisherURL=https://github.com/AbdullahKorayem/patchcord
DefaultDirName={autopf}\Patchcord
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
UninstallDisplayIcon={app}\Patchcord.exe
SetupIconFile=..\assets\icon.ico
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\out
OutputBaseFilename=Patchcord-windows-setup

[Tasks]
Name: desktopicon; Description: "Put an icon on the desktop"

[Files]
Source: "{#Exe}"; DestDir: "{app}"; DestName: "Patchcord.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"
Source: "..\THIRD-PARTY.md"; DestDir: "{app}"

[Icons]
Name: "{autoprograms}\Patchcord"; Filename: "{app}\Patchcord.exe"
Name: "{autodesktop}\Patchcord"; Filename: "{app}\Patchcord.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Patchcord.exe"; Description: "Open Patchcord"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=all program=""{app}\Patchcord.exe"""; Flags: runhidden; RunOnceId: "Firewall"

[UninstallDelete]
Type: files; Name: "{app}\firewall-allowed"

[Code]
{ Allows Patchcord in Windows Firewall now, so the app doesn't have to ask later. }
procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep = ssPostInstall then
    if Exec(ExpandConstant('{app}\Patchcord.exe'), '--add-firewall-rule', '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0) then
      SaveStringToFile(ExpandConstant('{app}\firewall-allowed'), '', False);
end;
