$ErrorActionPreference = 'Stop'
$helper = Join-Path (Split-Path -Parent $PSScriptRoot) 'src/uninstall-after-exit.ps1'
. $helper
$crates = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$shapePath = Join-Path $crates 'broscribe-platform/src/profile_cleanup.json'
$shapes = [IO.File]::ReadAllText($shapePath) | ConvertFrom-Json
$fixture = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'fixtures/cleanup-cases.json')) | ConvertFrom-Json
foreach ($case in $fixture.cases) {
  $shape = $shapes.($case.shape)
  $actual = if ($case.type -eq 'pattern') {
    Matches-Shape $case.path @($case.pattern)
  } elseif ($case.type -eq 'literal') {
    Matches-CleanupRule $case.path @{ literal = $true; files = @($case.pattern) } 'file'
  } else {
    Matches-CleanupRule $case.path $shape $case.type
  }
  if ([bool]$actual -ne $case.matches) {
    throw ("{0} {1} {2}: expected {3}, got {4} (pattern {5})" -f
      $case.shape, $case.type, $case.path, $case.matches, $actual, $case.pattern)
  }
}

$temp = Join-Path ([IO.Path]::GetTempPath()) ('broscribe-cleanup-' + [Guid]::NewGuid())
[void][IO.Directory]::CreateDirectory($temp)
try {
  $temp = [IO.Path]::GetFullPath($temp)
  foreach ($evidence in $fixture.evidence) {
    $root = Join-Path $temp $evidence.name
    [void][IO.Directory]::CreateDirectory($root)
    foreach ($relative in $evidence.dirs) {
      [void][IO.Directory]::CreateDirectory((Join-Path $root $relative))
    }
    foreach ($relative in $evidence.files) {
      $path = Join-Path $root $relative
      [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($path))
      [IO.File]::WriteAllText($path, 'synthetic file')
    }
    $detected = $false
    try { Assert-NoLibraryHere $root }
    catch {
      if (!$_.Exception.Message.StartsWith('The removal path contains a BroScribe library at ')) { throw }
      $detected = $true
    }
    if ($detected -ne $evidence.detected) { throw ('Unexpected library evidence for ' + $evidence.name) }
  }

  $model = Join-Path $temp 'test-model'
  $partial = Join-Path $model '.partial'
  [void][IO.Directory]::CreateDirectory($partial)
  [IO.File]::WriteAllText((Join-Path $partial '.entries.json'),
    '{"id":"test-model","files":["assets/model.onnx"],"dirs":["assets"],"sources":["model.tar.bz2"]}')
  $staged = Read-ModelShape $model
  foreach ($path in @('.partial/assets/model.onnx', '.partial/model.tar.bz2')) {
    if (!(Matches-CleanupRule $path $staged 'file')) { throw ('Missing staged file ' + $path) }
  }
  foreach ($path in @('assets/model.onnx', 'model.tar.bz2')) {
    if (Matches-CleanupRule $path $staged 'file') { throw ('Claimed root file before install ' + $path) }
  }
  [IO.File]::WriteAllText((Join-Path $partial '.entries.json'),
    '{"id":"test-model","files":["assets/model.onnx"],"dirs":["assets"],"sources":["model.tar.bz2"],"moved":["assets"]}')
  $promoted = Read-ModelShape $model
  foreach ($path in @('assets/model.onnx', '.partial/assets/model.onnx')) {
    if (!(Matches-CleanupRule $path $promoted 'file')) { throw ('Missing promoted file ' + $path) }
  }
  if (Matches-CleanupRule 'model.tar.bz2' $promoted 'file') { throw 'Claimed the archive at the model root' }
  [void][IO.Directory]::CreateDirectory((Join-Path $partial 'assets'))
  $unmoved = Read-ModelShape $model
  if (Matches-CleanupRule 'assets/model.onnx' $unmoved 'file') { throw 'Claimed a root file before its staged copy moved' }
  [IO.Directory]::Delete((Join-Path $partial 'assets'))
  [IO.File]::WriteAllText((Join-Path $partial '.entries.json'),
    '{"id":"test-model","files":["assets/model.onnx"],"dirs":["assets"],"sources":[],"moved":[]}')
  $unrecorded = Read-ModelShape $model
  if (Matches-CleanupRule 'assets/model.onnx' $unrecorded 'file') { throw 'Claimed a root file install never recorded moving' }
  [IO.File]::WriteAllText((Join-Path $partial '.entries.json'),
    '{"id":"test-model","files":["assets/model.onnx"],"dirs":["assets"]}')
  $legacy = Read-ModelShape $model
  if (!(Matches-CleanupRule '.partial/assets/model.onnx' $legacy 'file')) { throw 'Rejected a v0.1.0 staging record' }
  if (Matches-CleanupRule 'assets/model.onnx' $legacy 'file') { throw 'A v0.1.0 staging record claimed a root file' }
  # An install marker alone claims installed paths, never staged copies.
  $installed = Join-Path $temp 'installed-model'
  [void][IO.Directory]::CreateDirectory((Join-Path $installed '.partial'))
  [IO.File]::WriteAllText((Join-Path $installed '.verified'),
    '{"id":"installed-model","files":[{"path":"model.onnx"}],"sources":[{"file":"model.tar.bz2"}]}')
  $marked = Read-ModelShape $installed
  if (!(Matches-CleanupRule 'model.onnx' $marked 'file')) { throw 'Missing an installed file' }
  if (!(Matches-CleanupRule '.model-replacements/installed-model' $shapes.data 'models')) {
    throw 'Missing the previous model cleanup scope'
  }
  [IO.File]::WriteAllText((Join-Path $installed '.entries.json'),
    '{"id":"installed-model","files":["model.onnx",".verified"],"dirs":[]}')
  if (!(Matches-CleanupRule '.entries.json' (Read-ModelShape $installed) 'file')) {
    throw 'Missing the staging record left by an interrupted publication'
  }
  foreach ($path in @('.partial/model.onnx', '.partial/model.tar.bz2')) {
    if (Matches-CleanupRule $path $marked 'file') { throw ('An install marker claimed staged ' + $path) }
  }
  # Cleaning a staging folder itself never changes its model's record.
  $recordPath = Join-Path $partial '.entries.json'
  [IO.File]::WriteAllText($recordPath,
    '{"id":"test-model","files":["config.toml"],"dirs":[],"moved":["config.toml"]}')
  $before = [IO.File]::ReadAllBytes($recordPath)
  Clear-ModelMoves $partial @(@{ path = (Join-Path $partial 'config.toml'); kind = 'file' })
  if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($recordPath)) -ne [Convert]::ToBase64String($before)) {
    throw 'Changed the staging record of a model above the cleaned folder'
  }

  $profile = Join-Path $temp 'orphan-profile'
  $savedProfile = Join-Path $temp 'saved-profile'
  $savedSession = Join-Path $savedProfile 'journal/synthetic-saved'
  [void][IO.Directory]::CreateDirectory((Join-Path $savedSession 'mic'))
  [void][IO.Directory]::CreateDirectory((Join-Path $savedSession 'system'))
  [IO.File]::WriteAllText((Join-Path $savedSession 'session.json'),
    '{"session_id":"synthetic-saved","started_at":"2026-12-06T10:00:00Z"}')
  $savedMarker = Join-Path $savedSession '.broscribe-saved.json'
  $savedProof = Join-Path $savedSession '..broscribe-saved.json.mark'
  $validMarker = '{"capture":{"session":"synthetic-saved","started_at":"2026-12-06T10:00:00Z"}}'
  $validProof = ( @(
    '{', '  "mark": {', '    "full_file": {',
    '      "len": 77,',
    '      "sha256": "faab4954fdf4c66da2f2b362cf3965fec3e40c542b1ae0e504fa1a24113c5982"',
    '    }', '  },', '  "capture": {', '    "capture": {',
    '      "session": "synthetic-saved",', '      "started_at": "2026-12-06T10:00:00Z"',
    '    }', '  }', '}', ''
  ) -join "`n")
  $env:BROSCRIBE_UNINSTALL_DISCARD_UNSAVED = '0'
  foreach ($case in @('missing proof', 'wrong proof capture', 'changed proof bytes', 'mismatched marker')) {
    [IO.File]::WriteAllText($savedMarker, $validMarker)
    switch ($case) {
      'wrong proof capture' { [IO.File]::WriteAllText($savedProof, $validProof.Replace('synthetic-saved', 'another-session')) }
      'changed proof bytes' { [IO.File]::WriteAllText($savedProof, $validProof + ' ') }
      'mismatched marker' {
        [IO.File]::WriteAllText($savedProof, $validProof)
        [IO.File]::WriteAllText($savedMarker, $validMarker.Replace('synthetic-saved', 'another-session'))
      }
    }
    $blocked = $false
    try { Assert-NoUnsavedJournals $savedProfile }
    catch {
      if (!$_.Exception.Message.StartsWith('This profile holds unsaved')) { throw }
      $blocked = $true
    }
    if (!$blocked) { throw ('A saved journal with ' + $case + ' allowed cleanup') }
  }
  [IO.File]::WriteAllText($savedMarker, $validMarker)
  [IO.File]::WriteAllText($savedProof, $validProof)
  $savedChunk = Join-Path $savedSession 'mic/000000.f32'
  [IO.File]::WriteAllBytes($savedChunk, [BitConverter]::GetBytes([single]0.25))
  $blocked = $false
  try { Assert-NoUnsavedJournals $savedProfile }
  catch {
    if (!$_.Exception.Message.Contains($savedSession)) { throw }
    $blocked = $true
  }
  if (!$blocked) { throw 'Saved audio did not block cleanup' }
  [IO.File]::Delete($savedChunk)
  Assert-NoUnsavedJournals $savedProfile
  $unverifiedProofs = @('.broscribe-saved.json', '..broscribe-saved.json.mark', '.roster.json.mark', 'mic/.open-checkpoint', 'system/.open-checkpoint')
  foreach ($proof in $unverifiedProofs) {
    if ($proof -cne '.broscribe-saved.json') {
      [IO.File]::WriteAllText((Join-Path $savedSession $proof), 'synthetic proof')
    }
  }
  $kept = [Collections.Generic.List[string]]::new()
  $keptParents = [Collections.Generic.List[string]]::new()
  Remove-Owned $savedProfile 'data' @()
  if ([IO.File]::Exists((Join-Path $savedSession 'session.json'))) {
    throw 'Saved journal manifest was left behind'
  }
  foreach ($proof in $unverifiedProofs) {
    $path = Join-Path $savedSession $proof
    $expected = if ($proof -ceq '.broscribe-saved.json') { $validMarker } else { 'synthetic proof' }
    if (!$kept.Contains($path) -or [IO.File]::ReadAllText($path) -cne $expected) {
      throw ('A name-only cleanup changed or failed to report ' + $path)
    }
  }

  # A51-7: completion recorded in the journal ledger (the marker name held by
  # another file) is accepted for exactly that capture; audio still blocks.
  $ledgerProfile = Join-Path $temp 'ledger-profile'
  $ledgerSession = Join-Path $ledgerProfile 'journal/s-20261206-100000-abcd'
  [void][IO.Directory]::CreateDirectory((Join-Path $ledgerSession 'mic'))
  [IO.File]::WriteAllText((Join-Path $ledgerSession 'session.json'),
    '{"session_id":"s-20261206-100000-abcd","started_at":"2026-12-06T10:00:00Z"}')
  [IO.File]::WriteAllText((Join-Path $ledgerSession '.broscribe-saved.json'), '{"restored":true}')
  $ledgerStore = Join-Path $ledgerProfile 'journal/.ledger/0123456789abcdef'
  [void][IO.Directory]::CreateDirectory($ledgerStore)
  $ledgerFile = Join-Path $ledgerStore 'session-s-20261206-100000-abcd.json'
  $ledgerBytes = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'fixtures/saved-capture-ledger.json'))
  $env:BROSCRIBE_UNINSTALL_DISCARD_UNSAVED = '0'
  foreach ($case in @('no ledger', 'another capture', 'matching')) {
    switch ($case) {
      'another capture' { [IO.File]::WriteAllText($ledgerFile, $ledgerBytes.Replace('T10:00:00Z', 'T11:00:00Z')) }
      'matching' { [IO.File]::WriteAllText($ledgerFile, $ledgerBytes) }
    }
    $blocked = $false
    try { Assert-NoUnsavedJournals $ledgerProfile }
    catch {
      if (!$_.Exception.Message.StartsWith('This profile holds unsaved')) { throw }
      $blocked = $true
    }
    if ($blocked -ne ($case -cne 'matching')) { throw ('Ledger completion with ' + $case + ' was misjudged') }
  }
  $ledgerChunk = Join-Path $ledgerSession 'mic/000000.f32'
  [IO.File]::WriteAllBytes($ledgerChunk, [BitConverter]::GetBytes([single]0.25))
  $blocked = $false
  try { Assert-NoUnsavedJournals $ledgerProfile }
  catch {
    if (!$_.Exception.Message.Contains($ledgerSession)) { throw }
    $blocked = $true
  }
  if (!$blocked) { throw 'Audio beside ledger completion did not block cleanup' }

  $journal = Join-Path $profile 'journal'
  [void][IO.Directory]::CreateDirectory((Join-Path $journal '.discard'))
  $sessionPath = Join-Path $journal 'synthetic-session'
  $unverifiedChunks = [Collections.Generic.List[string]]::new()
  foreach ($track in @('mic', 'system')) {
    if ($track -ceq 'system') {
      $journal = Join-Path $journal '.profiles/0123456789abcdef0123456789abcdef'
      $sessionPath = Join-Path $journal 'synthetic-session'
    }
    $trackPath = Join-Path $journal ('synthetic-session/' + $track)
    [void][IO.Directory]::CreateDirectory($trackPath)
    $env:BROSCRIBE_UNINSTALL_DISCARD_UNSAVED = '0'
    [IO.File]::WriteAllText((Join-Path $trackPath 'notes.f32'), 'synthetic foreign file')
    [IO.File]::WriteAllText((Join-Path $trackPath '0000001.f32'), 'noncanonical sequence')
    Assert-NoUnsavedJournals $profile
    $chunk = Join-Path $trackPath '000000.f32'
    [IO.File]::WriteAllBytes($chunk, [BitConverter]::GetBytes([single]0.25))
    $blocked = $false
    try { Assert-NoUnsavedJournals $profile }
    catch {
      if (!$_.Exception.Message.Contains($sessionPath) -or
          $_.Exception.Message -notlike '*Move this folder away*--remove-data --discard-unsaved*') { throw }
      $blocked = $true
    }
    if (!$blocked) { throw 'An orphaned chunk did not block cleanup' }
    $env:BROSCRIBE_UNINSTALL_DISCARD_UNSAVED = '1'
    Assert-NoUnsavedJournals $profile
    $unverifiedChunks.Add($chunk)
    [IO.File]::Delete($chunk)
  }
  foreach ($chunk in $unverifiedChunks) {
    [IO.File]::WriteAllBytes($chunk, [BitConverter]::GetBytes([single]0.25))
  }
  $kept = [Collections.Generic.List[string]]::new()
  $keptParents = [Collections.Generic.List[string]]::new()
  Remove-Owned $profile 'data' @()
  if (@($kept | Where-Object { [IO.Path]::GetFileName($_) -ceq '000000.f32' }).Count -ne 2) {
    throw 'Chunks without verified journal ownership were not kept and reported'
  }
  if (!($kept | Where-Object { [IO.Path]::GetFileName($_) -ceq 'notes.f32' })) {
    throw 'Foreign audio-looking files were not kept and reported'
  }

  # Verified model cleanup (including an interrupted publication with sibling
  # `.verified` + `.entries.json` records at root and under `.partial`) must
  # delete payloads before records and dependent records before the markers that
  # prove them so a locked entry never leaves an orphaned record on retry.
  $modelProfile = Join-Path $temp 'model-order-profile'
  $modelDir = Join-Path $modelProfile 'models/synth-model'
  $modelPartial = Join-Path $modelDir '.partial'
  [void][IO.Directory]::CreateDirectory($modelPartial)
  $payloadFile = Join-Path $modelDir 'z-weights.bin'
  $verifiedFile = Join-Path $modelDir '.verified'
  $rootEntriesFile = Join-Path $modelDir '.entries.json'
  $stagedPayloadFile = Join-Path $modelPartial 'staged.bin'
  $stagedVerifiedFile = Join-Path $modelPartial '.verified'
  $stagedEntriesFile = Join-Path $modelPartial '.entries.json'
  [IO.File]::WriteAllText($payloadFile, 'synthetic weights')
  [IO.File]::WriteAllText($verifiedFile, '{"id":"synth-model","files":[{"path":"z-weights.bin"}]}')
  [IO.File]::WriteAllText($rootEntriesFile, '{"id":"synth-model","files":["z-weights.bin",".verified"],"dirs":[]}')
  [IO.File]::WriteAllText($stagedPayloadFile, 'staged weights')
  [IO.File]::WriteAllText($stagedVerifiedFile, '{}')
  [IO.File]::WriteAllText($stagedEntriesFile, '{"id":"synth-model","files":["staged.bin",".verified"],"dirs":[],"sources":[],"moved":[]}')
  $kept = [Collections.Generic.List[string]]::new()
  $keptParents = [Collections.Generic.List[string]]::new()
  $planTasks = [Collections.Generic.List[object]]::new()
  Plan-Owned $modelProfile $shapes.data '' @() $planTasks
  $orderedTasks = @(Sort-CleanupTasks $planTasks)
  $idxOf = {
    param($target)
    for ($i = 0; $i -lt $orderedTasks.Length; $i++) {
      if ($orderedTasks[$i].path -ceq $target) { return $i }
    }
    return -1
  }
  $payloadIdx = & $idxOf $payloadFile
  $stagedPayloadIdx = & $idxOf $stagedPayloadFile
  $stagedVerifiedIdx = & $idxOf $stagedVerifiedFile
  $stagedEntriesIdx = & $idxOf $stagedEntriesFile
  $rootEntriesIdx = & $idxOf $rootEntriesFile
  $verifiedIdx = & $idxOf $verifiedFile
  foreach ($pair in @(
    @{ first = $stagedPayloadIdx; second = $stagedVerifiedIdx; label = 'staged payload before .partial/.verified' },
    @{ first = $stagedVerifiedIdx; second = $stagedEntriesIdx; label = '.partial/.verified before .partial/.entries.json' },
    @{ first = $stagedEntriesIdx; second = $rootEntriesIdx; label = '.partial/.entries.json before root .entries.json' },
    @{ first = $payloadIdx; second = $rootEntriesIdx; label = 'model payload before root .entries.json' },
    @{ first = $rootEntriesIdx; second = $verifiedIdx; label = 'root .entries.json before root .verified' }
  )) {
    if ($pair.first -lt 0 -or $pair.second -lt 0 -or $pair.first -ge $pair.second) {
      throw ("Cleanup ordering violated ({0}): {1} vs {2}" -f $pair.label, $pair.first, $pair.second)
    }
  }
  if ([Environment]::OSVersion.Platform -eq 'Win32NT') {
    $lock = [IO.File]::Open($payloadFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::None)
    $failed = $false
    try {
      try { Remove-Owned $modelProfile 'data' @() } catch { $failed = $true }
    } finally { $lock.Dispose() }
    if (!$failed) { throw 'Locked model payload did not fail removal' }
    if (!(Test-Path -LiteralPath $verifiedFile) -or !(Test-Path -LiteralPath $rootEntriesFile)) {
      throw 'Ownership records were deleted before the locked model payload'
    }
    $lock = [IO.File]::Open($rootEntriesFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::None)
    $failed = $false
    try {
      try { Remove-Owned $modelProfile 'data' @() } catch { $failed = $true }
    } finally { $lock.Dispose() }
    if (!$failed) { throw 'Exclusively locked root .entries.json did not fail removal' }
    if (!(Test-Path -LiteralPath $verifiedFile) -or !(Test-Path -LiteralPath $rootEntriesFile)) {
      throw 'Root .verified was deleted when sibling .entries.json could not be read'
    }
    $lock = [IO.File]::Open($rootEntriesFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    $failed = $false
    try {
      try { Remove-Owned $modelProfile 'data' @() } catch { $failed = $true }
    } finally { $lock.Dispose() }
    if (!$failed) { throw 'Delete-locked (FileShare.Read) root .entries.json did not fail removal' }
    if (!(Test-Path -LiteralPath $verifiedFile) -or !(Test-Path -LiteralPath $rootEntriesFile)) {
      throw 'Root .verified was deleted before delete-locked sibling .entries.json'
    }
  }
  Remove-Owned $modelProfile 'data' @()
  if (Test-Path -LiteralPath $modelProfile) {
    throw 'Retry after unlocking model entries did not remove the model folder'
  }

  $outside = Join-Path $temp 'outside-journal'
  [void][IO.Directory]::CreateDirectory($outside)
  $linkProfile = Join-Path $temp 'linked-profile'
  $linkJournal = Join-Path $linkProfile 'journal'
  [void][IO.Directory]::CreateDirectory($linkProfile)
  $linkKind = if ([Environment]::OSVersion.Platform -eq 'Win32NT') { 'Junction' } else { 'SymbolicLink' }
  foreach ($link in @($linkJournal, (Join-Path $linkJournal 'linked-session'))) {
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($link))
    [void](New-Item -ItemType $linkKind -Path $link -Target $outside)
    try {
      $blocked = $false
      try { Assert-NoUnsavedJournals $linkProfile }
      catch {
        if (!$_.Exception.Message.StartsWith('Cannot verify journals at ') -or
            !$_.Exception.Message.Contains($link)) { throw }
        $blocked = $true
      }
      if (!$blocked) { throw ('Journal link did not block cleanup: ' + $link) }
    } finally {
      [IO.Directory]::Delete($link, $false)
    }
  }
  Remove-Item Env:BROSCRIBE_UNINSTALL_DISCARD_UNSAVED

  $receipt = Join-Path $temp 'receipt.txt'
  $line = ([string][char]0x00E9) * 1000
  Write-CleanupReceipt $receipt 'Done. Removed 1 entries.' ((,$line) * 400)
  if ([IO.File]::ReadAllText($receipt) -cne 'Done. Removed 1 entries.') { throw 'Receipt status contains details' }
  $detailPath = $receipt + '.details'
  if ([IO.FileInfo]::new($detailPath).Length -gt 65536) { throw 'Receipt details exceed the reader bound' }
  $details = [IO.File]::ReadAllText($detailPath)
  if ($details -cnotmatch 'Omitted 368 additional detail lines\.') { throw 'Incorrect receipt omission count' }

  if ([Environment]::OSVersion.Platform -eq 'Win32NT') {
    $reference = Join-Path $temp 'BroScribe.uninstall-helper.json'
    $otherReceipt = Join-Path $temp 'other-receipt.txt'
    $other = $otherReceipt | ConvertTo-Json -Compress
    [IO.File]::WriteAllText($reference, $other)
    if ((Remove-HelperReference $reference $receipt) -or [IO.File]::ReadAllText($reference) -cne $other) {
      throw 'A reference to another receipt was reported or removed'
    }
    [IO.File]::WriteAllText($reference, 'invalid JSON')
    $result = Remove-HelperReference $reference $receipt
    if (!$result.kept.StartsWith("kept: $reference (could not be checked: ") -or
        [IO.File]::ReadAllText($reference) -cne 'invalid JSON') {
      throw 'An invalid receipt reference was removed or left without an explanation'
    }
    $blockedReference = [IO.Path]::Combine($reference, 'nested.json')
    $result = Remove-HelperReference $blockedReference $receipt
    if (!$result.kept.StartsWith("kept: $blockedReference (could not be checked: ")) {
      throw 'An invalid reference parent was left without an explanation'
    }
    [IO.File]::WriteAllText($reference, (('\\?\' + $receipt) | ConvertTo-Json -Compress))
    $result = Remove-HelperReference ('\\?\' + $reference) $receipt
    if ($result.removed -cne $reference -or [IO.File]::Exists($reference)) {
      throw 'Matching receipt reference was not removed and reported in plain form'
    }
    if (Remove-HelperReference $reference $receipt) { throw 'Missing receipt reference was removed' }
  }
} finally {
  [IO.Directory]::Delete($temp, $true)
}
Write-Output ("Passed {0} cleanup matcher cases, {1} evidence cases, model promotion and receipt bounds." -f
  $fixture.cases.Count, $fixture.evidence.Count)
