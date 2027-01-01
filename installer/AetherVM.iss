; Makes AetherVM's installer with Inno Setup 6.7. Run build.ps1, which builds the programs first.
;
; Android, the ARM translator and the renderer are other projects' work. The installer does not contain
; them, but downloads them from where those projects publish them. The renderer is a part of the Android
; SDK, so its licence must be accepted first.
;
; The firmware, the BIOS and the TPM are in the installer, with their licences. iPXE's drivers for network
; start are downloaded from Ubuntu: its licence, the GPL, asks whoever passes them on to offer their
; source, too, as Ubuntu does.

#ifndef Version
  #define Version "0.1.0"
#endif
#ifndef Programs
  #define Programs "..\target\release"
#endif
#define Firmware "..\images\firmware"
; Tests can name another page, and ask for what is already there.
#ifndef ImagePage
  #define ImagePage "https://ci.android.com/builds/submitted/17174557/aosp_cf_x86_64_only_phone-userdebug/latest/view/aosp_cf_x86_64_only_phone-img-17174557.zip"
#endif

[Setup]
AppId={{6F0D4C1E-3B0B-4B5E-9C55-2B9E6A7D1F48}
AppName=AetherVM
AppVersion={#Version}
AppPublisherURL=https://github.com/rhuda21/AetherVM
DefaultDirName={localappdata}\Programs\AetherVM
DefaultGroupName=AetherVM
DisableProgramGroupPage=yes
; AetherVM keeps its machines beside its programs, so it needs a folder that the user may change.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.19041
OutputDir=..\target\installer
OutputBaseFilename=AetherVM-{#Version}-setup
SetupIconFile=..\apps\aethervm-player\aethervm.ico
UninstallDisplayIcon={app}\AetherVM.exe
WizardStyle=modern dynamic
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes

[Tasks]
Name: hypervisor; Description: "Switch on the Windows Hypervisor Platform, which AetherVM needs (asks for permission)"; GroupDescription: "Windows:"; Check: not HypervisorIsOn
Name: android; Description: "Download Android 17 from Google's build server (1.3 GB, needs 5 GB on the disk)"; GroupDescription: "Android:"; Check: not HasAndroid
Name: translator; Description: "Download Teto, which runs apps made for ARM phones (6 MB)"; GroupDescription: "Android:"; Check: not HasTranslator
Name: renderer; Description: "Download the graphics renderer from Google's Android Emulator (460 MB)"; GroupDescription: "Android:"; Check: not HasRenderer
Name: networkstart; Description: "Download iPXE, which starts machines from the network with Intel and AMD cards (2 MB)"; GroupDescription: "Virtual machines:"; Check: not IsUpdate and not HasNetworkStart
Name: desktop; Description: "Put AetherVM on the desktop"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#Programs}\AetherVM.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\AetherVMManager.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\aethervm-player.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\aethervm_vulkan.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Firmware}\aethervm-uefi.fd"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\OVMF_VARS_4M.fd"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\OVMF_VARS_4M.ms.fd"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\copyright.txt"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\aethervm_tpm.dll"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\tpm copyright.txt"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\bios-256k.bin"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\vgabios-stdvga.bin"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\vgabios-virtio.bin"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\vgabios-vmware.bin"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "{#Firmware}\seabios copyright.txt"; DestDir: "{app}\images\firmware"; Flags: ignoreversion
Source: "firmware\*.txt"; DestDir: "{app}\images\firmware"; Flags: ignoreversion

[Icons]
Name: "{group}\AetherVM"; Filename: "{app}\AetherVM.exe"; Comment: "Android"
Name: "{group}\AetherVM Manager"; Filename: "{app}\AetherVMManager.exe"; Comment: "Virtual machines for Linux and Windows"
Name: "{userdesktop}\AetherVM"; Filename: "{app}\AetherVM.exe"; Tasks: desktop

[Run]
Filename: "{app}\AetherVM.exe"; Description: "Start AetherVM"; Flags: postinstall nowait skipifsilent; Check: CanStart
; AetherVM installs its updates silently, and then tells about it.
Filename: "{app}\AetherVM.exe"; Parameters: "--updated"; Flags: nowait; Check: IsUpdate

[UninstallDelete]
Type: files; Name: "{app}\images\firmware\efi-*.rom"
Type: files; Name: "{app}\images\firmware\ipxe copyright.txt"
Type: dirifempty; Name: "{app}\images\firmware"
Type: dirifempty; Name: "{app}\images"
Type: filesandordirs; Name: "{localappdata}\AetherVM\updates"
Type: dirifempty; Name: "{localappdata}\AetherVM"

[Code]
const
  ImagePage = '{#ImagePage}';
  ImageHash = '08fb01061d87741336e027e1e46cfb3c5244a484b62e07aa0550687937923d74';
  TranslatorUrl = 'https://github.com/denialwm/droidloom/releases/download/packages/teto-18e25b04619a-android17-17174557-x86_64.tar.zst';
  TranslatorHash = '0e44fd300d2678a52197079a02c7f13e788b5c4028ae9efd06082f4a420f111a';
  NetworkStartUrl = 'https://launchpad.net/ubuntu/+archive/primary/+files/ipxe-qemu_1.21.1%2Bgit-20220113.fbbdc3926-0ubuntu2_all.deb';
  NetworkStartHash = '1f1612934b6ddaf4dd633760dfe5ef2a79ea2507341fd5efe394ff589a044707';
  SdkPage = 'https://dl.google.com/android/repository/repository2-3.xml';
  RendererUrl = 'https://dl.google.com/android/repository/emulator-windows_x64-16970787.zip';
  { Google only publishes this kind of checksum. }
  RendererSha1 = '7599293267e61ce67423f87848ff8219da09258b';
  RestartCode = 3010;

var
  DownloadPage: TDownloadWizardPage;
  UnpackPage: TOutputMarqueeProgressWizardPage;
  LicencePage: TWizardPage;
  LicenceText: TNewMemo;
  LicenceAccepted: TNewCheckBox;
  HypervisorKnown, HypervisorOn, MustRestart: Boolean;

function HypervisorIsOn: Boolean;
var
  Locator, Service, Features: Variant;
begin
  if not HypervisorKnown then begin
    HypervisorKnown := True;
    try
      Locator := CreateOleObject('WbemScripting.SWbemLocator');
      Service := Locator.ConnectServer('.', 'root\cimv2');
      Features := Service.ExecQuery('SELECT * FROM Win32_OptionalFeature WHERE Name = "HypervisorPlatform" AND InstallState = 1');
      HypervisorOn := Features.Count > 0;
    except
      Log('Cannot ask for the hypervisor: ' + GetExceptionMessage);
    end;
  end;
  Result := HypervisorOn;
end;

function HasAndroid: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\images\cuttlefish\image\super.img'));
end;

function HasTranslator: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\images\cuttlefish\translator\system\lib64\libberberis_arm64.so'));
end;

function HasNetworkStart: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\images\firmware\efi-e1000e.rom'));
end;

{ The places where AetherVM looks for it, see gpu.rs }
function HasRenderer: Boolean;
var
  Drive: Integer;
  Renderer: String;
begin
  Renderer := '\emulator\lib64\libgfxstream_backend.dll';
  Result := FileExists(ExpandConstant('{app}\sdk') + Renderer)
    or FileExists(GetEnv('ANDROID_HOME') + Renderer)
    or FileExists(GetEnv('ANDROID_SDK_ROOT') + Renderer)
    or FileExists(ExpandConstant('{localappdata}\Android\Sdk') + Renderer);
  for Drive := Ord('C') to Ord('Z') do
    Result := Result or FileExists(Chr(Drive) + ':\Android\Sdk' + Renderer);
#ifdef AskForRenderer
  Result := False;
#endif
end;

{ Nobody can accept the licence when the installer runs silently. }
function WantsRenderer: Boolean;
begin
  Result := WizardIsTaskSelected('renderer') and LicenceAccepted.Checked;
end;

function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:UPDATE|0}') = '1';
end;

function CanStart: Boolean;
begin
  Result := HasAndroid and not MustRestart and (HypervisorIsOn or WizardIsTaskSelected('hypervisor'));
end;

procedure InitializeWizard;
begin
  LicencePage := CreateCustomPage(wpSelectTasks, 'Licence of the graphics renderer', 'The renderer is a part of Google''s Android SDK. Please read Google''s terms.');
  LicenceAccepted := TNewCheckBox.Create(LicencePage);
  LicenceAccepted.Parent := LicencePage.Surface;
  LicenceAccepted.Width := LicencePage.SurfaceWidth;
  LicenceAccepted.Height := ScaleY(20);
  LicenceAccepted.Top := LicencePage.SurfaceHeight - LicenceAccepted.Height;
  LicenceAccepted.Anchors := [akLeft, akRight, akBottom];
  LicenceAccepted.Caption := 'I accept the terms of the Android SDK licence';
  LicenceAccepted.Enabled := False;
  LicenceText := TNewMemo.Create(LicencePage);
  LicenceText.Parent := LicencePage.Surface;
  LicenceText.Width := LicencePage.SurfaceWidth;
  LicenceText.Height := LicenceAccepted.Top - ScaleY(8);
  LicenceText.Anchors := [akLeft, akTop, akRight, akBottom];
  LicenceText.ScrollBars := ssVertical;
  LicenceText.ReadOnly := True;
  DownloadPage := CreateDownloadPage('Downloading', 'Android and the renderer come from Google, the ARM translator from GitHub, and iPXE from Ubuntu.', nil);
  UnpackPage := CreateOutputMarqueeProgressPage('Unpacking', 'This can take some minutes.');
end;

{ The build server's page contains a link to the file that works for a short time only. }
function FindImageUrl: String;
var
  Page: AnsiString;
  Start, Length_: Integer;
begin
  DownloadTemporaryFile(ImagePage, 'image.html', '', nil);
  if not LoadStringFromFile(ExpandConstant('{tmp}\image.html'), Page) then
    RaiseException('The build server''s page cannot be read.');
  Result := String(Page);
  Start := Pos('"artifactUrl":"', Result);
  if Start = 0 then
    RaiseException('The build server no longer offers this Android image.');
  Delete(Result, 1, Start + 14);
  Length_ := Pos('"', Result) - 1;
  Result := Copy(Result, 1, Length_);
  StringChangeEx(Result, '\u003d', '=', True);
  StringChangeEx(Result, '\u0026', '&', True);
  StringChangeEx(Result, '\/', '/', True);
end;

procedure LoadLicence;
var
  Page: AnsiString;
  Text: String;
begin
  if LicenceAccepted.Enabled then
    Exit;
  try
    DownloadTemporaryFile(SdkPage, 'sdk.xml', '', nil);
    if not LoadStringFromFile(ExpandConstant('{tmp}\sdk.xml'), Page) then
      RaiseException('Google''s list of packages cannot be read.');
    Text := UTF8Decode(Page);
    Delete(Text, 1, Pos('<license id="android-sdk-license"', Text) - 1);
    Delete(Text, 1, Pos('>', Text));
    Text := Copy(Text, 1, Pos('</license>', Text) - 1);
    if Text = '' then
      RaiseException('Google''s list of packages has no licence.');
    StringChangeEx(Text, #13#10, #10, True);
    StringChangeEx(Text, #10, #13#10, True);
    StringChangeEx(Text, '&lt;', '<', True);
    StringChangeEx(Text, '&gt;', '>', True);
    StringChangeEx(Text, '&quot;', '"', True);
    StringChangeEx(Text, '&apos;', '''', True);
    StringChangeEx(Text, '&amp;', '&', True);
    LicenceText.Text := Text;
    LicenceAccepted.Enabled := True;
  except
    LicenceText.Text := 'Google''s terms cannot be shown, so the renderer cannot be downloaded. Go back and untick it, or try again.'#13#10#13#10 + GetExceptionMessage;
  end;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := (PageID = LicencePage.ID) and (WizardSilent or not WizardIsTaskSelected('renderer'));
end;

function Download: Boolean;
begin
  Result := True;
  if not WizardIsTaskSelected('android') and not WizardIsTaskSelected('translator') and not WizardIsTaskSelected('networkstart') and not WantsRenderer then
    Exit;
  DownloadPage.Clear;
  DownloadPage.Show;
  try
    repeat
      Result := True;
      try
        DownloadPage.Clear;
        if WizardIsTaskSelected('android') then
          DownloadPage.Add(FindImageUrl, 'android.zip', ImageHash);
        if WizardIsTaskSelected('translator') then
          DownloadPage.Add(TranslatorUrl, 'teto.tar.zst', TranslatorHash);
        if WizardIsTaskSelected('networkstart') then
          DownloadPage.Add(NetworkStartUrl, 'ipxe.deb', NetworkStartHash);
        if WantsRenderer then
          DownloadPage.Add(RendererUrl, 'renderer.zip', '');
        DownloadPage.Download;
        if WantsRenderer and (GetSHA1OfFile(ExpandConstant('{tmp}\renderer.zip')) <> RendererSha1) then
          RaiseException('The renderer was damaged on its way.');
      except
        Result := False;
        if DownloadPage.AbortedByUser then
          Exit;
        if SuppressibleMsgBox('The download failed. AetherVM itself can still be installed: go back and untick the downloads.'#13#10#13#10 + GetExceptionMessage, mbError, MB_RETRYCANCEL, IDCANCEL) = IDCANCEL then
          Exit;
      end;
    until Result;
  finally
    DownloadPage.Hide;
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpReady then
    Result := Download
  else if (CurPageID = LicencePage.ID) and not LicenceAccepted.Checked then begin
    MsgBox('The renderer can only be downloaded if you accept Google''s terms. To go on without it, go back and untick it.', mbInformation, MB_OK);
    Result := False;
  end;
end;

{ Unpacks beside the target first, so that a half unpacked folder is never taken for a whole one. }
procedure Unpack(Archive, Folder, Parts: String);
var
  Code: Integer;
  Target, Partial: String;
begin
  Target := ExpandConstant('{app}\') + Folder;
  Partial := Target + '.partial';
  DelTree(Partial, True, True, True);
  if DirExists(Target) then
    RemoveDir(Target);
  if not ForceDirectories(Partial) then
    RaiseException('Cannot create ' + Partial);
  if not Exec(ExpandConstant('{sys}\tar.exe'), '-xf "' + ExpandConstant('{tmp}\') + Archive + '" -C "' + Partial + '" ' + Parts, '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then begin
    DelTree(Partial, True, True, True);
    RaiseException('Windows cannot unpack ' + Archive + ' (' + IntToStr(Code) + ').');
  end;
  if not RenameFile(Partial, Target) then
    RaiseException('Cannot rename ' + Partial);
  DeleteFile(ExpandConstant('{tmp}\') + Archive);
end;

{ The renderer needs Microsoft's C++ runtime, which the emulator has in its main folder. AetherVM loads
  the renderer without the emulator, so Windows only looks in the renderer's own folder. }
procedure GiveRendererItsRuntime;
var
  Folder: String;
  Found: TFindRec;
begin
  Folder := ExpandConstant('{app}\sdk\emulator\');
  if FindFirst(Folder + '*.dll', Found) then
    try
      repeat
        if not RenameFile(Folder + Found.Name, Folder + 'lib64\' + Found.Name) then
          RaiseException('Cannot move ' + Found.Name);
      until not FindNext(Found);
    finally
      FindClose(Found);
    end;
end;

{ A package of Ubuntu is an archive with another one in it. }
procedure UnpackNetworkStart;
var
  Code: Integer;
  Tar, Source, Target: String;
  Names: TArrayOfString;
  I: Integer;
begin
  Tar := ExpandConstant('{sys}\tar.exe');
  Source := ExpandConstant('{tmp}\ipxe');
  Target := ExpandConstant('{app}\images\firmware\');
  if not ForceDirectories(Source) or not ForceDirectories(Target) then
    RaiseException('Cannot create ' + Target);
  if not Exec(Tar, '-xf "' + Source + '.deb" -C "' + Source + '" data.tar.zst', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0)
    or not Exec(Tar, '-xf "' + Source + '\data.tar.zst" -C "' + Source + '" --strip-components 5 "./usr/lib/ipxe/qemu/efi-*.rom" ./usr/share/doc/ipxe-qemu/copyright', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    RaiseException('Windows cannot unpack iPXE (' + IntToStr(Code) + ').');
  Names := ['efi-e1000.rom', 'efi-pcnet.rom', 'efi-e1000e.rom'];
  if not CopyFile(Source + '\copyright', Target + 'ipxe copyright.txt', False) then
    RaiseException('Cannot copy the licence of iPXE.');
  for I := 0 to GetArrayLength(Names) - 1 do
    if not CopyFile(Source + '\' + Names[I], Target + Names[I], False) then
      RaiseException('Cannot copy ' + Names[I]);
end;

procedure UnpackDownloads;
begin
  UnpackPage.Show;
  try
    UnpackPage.Animate;
    try
      if WizardIsTaskSelected('networkstart') then begin
        UnpackPage.SetText('Network start...', '');
        UnpackNetworkStart;
      end;
      if WizardIsTaskSelected('android') then begin
        UnpackPage.SetText('Android...', '');
        Unpack('android.zip', 'images\cuttlefish\image', '');
      end;
      if WizardIsTaskSelected('translator') then begin
        UnpackPage.SetText('ARM translator...', '');
        { Everything in it is in a folder with the version's name. }
        Unpack('teto.tar.zst', 'images\cuttlefish\translator', '--strip-components 1');
      end;
      if WantsRenderer then begin
        UnpackPage.SetText('Graphics renderer...', '');
        { Without the emulator itself and its windows }
        Unpack('renderer.zip', 'sdk', '--exclude "emulator/lib64/qt" emulator/lib64 emulator/LICENSE emulator/NOTICE.txt "emulator/msvcp140*.dll" "emulator/vcruntime140*.dll"');
        GiveRendererItsRuntime;
      end;
    except
      SuppressibleMsgBox(GetExceptionMessage + #13#10#13#10 + 'Run the installer again to retry.', mbError, MB_OK, IDOK);
    end;
  finally
    UnpackPage.Hide;
  end;
end;

procedure SwitchHypervisorOn;
var
  Code: Integer;
begin
  if not ShellExec('runas', ExpandConstant('{sys}\dism.exe'), '/Online /Enable-Feature /FeatureName:HypervisorPlatform /All /NoRestart', '', SW_HIDE, ewWaitUntilTerminated, Code) or ((Code <> 0) and (Code <> RestartCode)) then
    SuppressibleMsgBox('The Windows Hypervisor Platform is still off, and AetherVM cannot run without it. You can switch it on later under "Turn Windows features on or off".', mbError, MB_OK, IDOK)
  else
    MustRestart := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then
    Exit;
  UnpackDownloads;
  if WizardIsTaskSelected('hypervisor') then
    SwitchHypervisorOn;
end;

function NeedRestart: Boolean;
begin
  Result := MustRestart;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = LicencePage.ID then
    LoadLicence;
  if (CurPageID = wpFinished) and not HasRenderer then
    WizardForm.FinishedLabel.Caption := WizardForm.FinishedLabel.Caption + #13#10#13#10 +
      'For fast graphics, also install the Android Emulator with Android Studio (developer.android.com/studio). Without it, Android draws on the processor, which is much slower.';
end;

{ Uninstalling only removes the programs, unless the user wants the rest gone, too. }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Images: String;
begin
  Images := ExpandConstant('{app}\images');
  if CurUninstallStep = usPostUninstall then
    DelTree(ExpandConstant('{app}\sdk'), True, True, True);
  if (CurUninstallStep = usPostUninstall) and DirExists(Images) then
    if SuppressibleMsgBox('Also delete Android and all virtual machines, with their apps, files and disks?'#13#10#13#10 + Images + #13#10#13#10'This cannot be undone.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then begin
      DelTree(Images, True, True, True);
    end;
  if CurUninstallStep = usPostUninstall then
    RemoveDir(ExpandConstant('{app}'));
end;
