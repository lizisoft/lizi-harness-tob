#ifndef AppVersion
  #define AppVersion "3.0.0"
#endif
#ifndef SourceDistDir
  #define SourceDistDir "..\dist"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist\release"
#endif

[Setup]
AppId={{34B65627-D8FE-497C-B6D3-CBF883AEFED2}
AppName=栗子企业工作台
VersionInfoVersion={#AppVersion}.0
VersionInfoProductVersion={#AppVersion}
AppVerName=栗子企业工作台 v{#AppVersion}
AppPublisher=Lizi Business
DefaultDirName={autopf}\Lizi Business
DefaultGroupName=栗子企业工作台
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=Lizi-Business-v{#AppVersion}-windows-x64-setup
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\lizi-studio.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDistDir}\lizi-studio.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDistDir}\lizi.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LIZI.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.en.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\docs\*.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "..\docs\screenshots\*.png"; DestDir: "{app}\docs\screenshots"; Flags: ignoreversion
Source: "..\clients\remote\relay.py"; DestDir: "{app}\clients\remote"; Flags: ignoreversion
Source: "..\scripts\verify-evals.py"; DestDir: "{app}\scripts"; Flags: ignoreversion
Source: "..\evals\*.py"; DestDir: "{app}\evals"; Flags: ignoreversion
Source: "..\sdk\lizi-extension.schema.json"; DestDir: "{app}\sdk"; Flags: ignoreversion
Source: "..\extensions\examples\review-workflow\lizi-extension.json"; DestDir: "{app}\extensions\examples\review-workflow"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\栗子企业工作台"; Filename: "{app}\lizi-studio.exe"
Name: "{autodesktop}\栗子企业工作台"; Filename: "{app}\lizi-studio.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\lizi-studio.exe"; Description: "{cm:LaunchProgram,栗子企业工作台}"; Flags: nowait postinstall skipifsilent
