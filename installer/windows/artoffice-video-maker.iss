; ARTOFFICE広報動画作成ソフト - Windows インストーラー定義 (Inno Setup 6)

#ifndef MyAppVersion
  #define MyAppVersion "0.6.0"
#endif
#ifndef StageDir
  #define StageDir "..\..\dist\stage"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\artifacts"
#endif

[Setup]
AppId={{8F9C3F1A-6E7D-4C2B-9A41-2D8F1E3A7B50}
AppName=ARTOFFICE広報動画作成ソフト
AppVersion={#MyAppVersion}
AppPublisher=Yuto-0906
DefaultDirName={autopf}\ARTOFFICE広報動画作成ソフト
DefaultGroupName=ARTOFFICE広報動画作成ソフト
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ChangesAssociations=yes
SetupIconFile=..\..\assets\icons\icon.ico
UninstallDisplayIcon={app}\artoffice-video-maker.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=ARTOFFICE-video-maker-v{#MyAppVersion}-windows-x64-setup
LicenseFile=..\..\THIRD_PARTY_NOTICES.md

[Languages]
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\artoffice-video-maker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\ARTOFFICE広報動画作成ソフト"; Filename: "{app}\artoffice-video-maker.exe"
Name: "{group}\アンインストール"; Filename: "{uninstallexe}"
Name: "{autodesktop}\ARTOFFICE広報動画作成ソフト"; Filename: "{app}\artoffice-video-maker.exe"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Classes\.aovproj\OpenWithProgids"; ValueType: string; ValueName: "ARTOFFICEVideoMaker.Project"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\ARTOFFICEVideoMaker.Project"; ValueType: string; ValueName: ""; ValueData: "ARTOFFICE プロジェクトファイル"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\ARTOFFICEVideoMaker.Project\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\artoffice-video-maker.exe,0"
Root: HKA; Subkey: "Software\Classes\ARTOFFICEVideoMaker.Project\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\artoffice-video-maker.exe"" ""%1"""

[Run]
Filename: "{app}\artoffice-video-maker.exe"; Description: "{cm:LaunchProgram,ARTOFFICE広報動画作成ソフト}"; Flags: nowait postinstall skipifsilent
