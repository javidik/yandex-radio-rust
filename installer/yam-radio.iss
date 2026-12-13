; YamRadio — установщик Яндекс Радио (Rust, Windows)
; Собирается в GitHub Actions (jobs installer-i686 / installer-x64):
;   ISCC.exe /DOutputName=yam-radio-setup-i686 installer\yam-radio.iss
; Перед компиляцией CI копирует yam-radio.exe рядом с этим файлом.

#ifndef OutputName
  #define OutputName "yam-radio-setup"
#endif

[Setup]
AppId={{9C2E7A41-5B3D-4E6A-8F10-2D6B5A7C9E01}
AppName=YamRadio
AppVersion=0.1.0
AppPublisher=javidik
AppPublisherURL=https://github.com/javidik/yandex-radio-rust
DefaultDirName={localappdata}\Programs\YamRadio
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=Output
OutputBaseFilename={#OutputName}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на рабочем столе"; GroupDescription: "Дополнительно:"; Flags: unchecked

[Files]
Source: "yam-radio.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\YamRadio"; Filename: "{app}\yam-radio.exe"
Name: "{autodesktop}\YamRadio"; Filename: "{app}\yam-radio.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\yam-radio.exe"; Description: "Запустить YamRadio"; Flags: nowait postinstall skipifsilent
