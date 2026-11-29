$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$project = Split-Path -Parent $PSScriptRoot
$directory = Join-Path $project ("target\print-geometry-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $directory -Force | Out-Null
$engine = Join-Path $directory 'print-engine.ps1'
# Windows PowerShell needs a BOM for the Chinese strings in the embedded C#.
[IO.File]::WriteAllText($engine, [IO.File]::ReadAllText((Join-Path $project 'assets\print-engine.ps1')), [Text.UTF8Encoding]::new($true))
function Assert($condition, $message) { if (-not $condition) { throw $message } }
$pages = @()
foreach ($size in @(@(432,288), @(288,432))) {
    $imagePath = Join-Path $directory ("source-" + $pages.Count + '.png')
    $bitmap = [Drawing.Bitmap]::new([int]($size[0]*150/72), [int]($size[1]*150/72))
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.Clear([Drawing.Color]::Red)
        $bitmap.Save($imagePath, [Drawing.Imaging.ImageFormat]::Png)
    } finally { $graphics.Dispose(); $bitmap.Dispose() }
    $mark = @{ start=0; end=1; text='A note in the side column'; color='yellow'; kind='note'; rects=,@(100,100,40,12) }
    $pages += @{ image=$imagePath; width=$size[0]; height=$size[1]; marks=@($mark); lazy=$true }
}
$source = @{ reflow=$false; title='Geometry'; font_size=14; pages=$pages }
$job = Join-Path $directory 'source.json'
$source | ConvertTo-Json -Depth 10 | Set-Content -Encoding UTF8 $job
foreach ($case in @('original', 'custom', 'notes', 'flow')) {
    $output = Join-Path $directory $case
    New-Item -ItemType Directory -Path $output | Out-Null
    $settings = @{ paper='A4'; landscape=$false; margin_mm=25; color=$true; notes=($case -eq 'notes'); highlights=$true; duplex=0; first_note_left=$false; range='' }
    if ($case -eq 'notes') { $settings.first_note_left=$true; $settings.duplex=1 }
    if ($case -eq 'custom') { $settings.paper='Legal'; $settings.landscape=$true; $settings.margin_mm=30 }
    $source.reflow = $case -eq 'flow'
    $source | ConvertTo-Json -Depth 10 | Set-Content -Encoding UTF8 $job
    $settingsFile = Join-Path $output 'settings.json'
    $settings | ConvertTo-Json | Set-Content -Encoding UTF8 $settingsFile
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $engine -Mode render -Job $job -Settings $settingsFile -OutputDirectory $output
    Assert ($LASTEXITCODE -eq 0) "Engine failed: $case"
    $layout = Get-Content (Join-Path $output 'layout.json') -Raw | ConvertFrom-Json
    for ($index=0; $index -lt 2; $index++) {
        $image = [Drawing.Bitmap]::new((Join-Path $output ('page-{0:D5}.png' -f ($index+1))))
        try {
            if ($case -eq 'flow') {
                Assert ($layout[$index].content_y -gt 0) 'Flow margin was lost'
                Assert ($image.GetPixel(5,5).ToArgb() -eq [Drawing.Color]::White.ToArgb()) 'Flow margin should be white'
            } else {
                Assert ($image.Width -eq [int]($pages[$index].width*150/72)) 'Source width changed'
                Assert ($image.Height -eq [int]($pages[$index].height*150/72)) 'Source height changed'
                Assert ($layout[$index].content_y -eq 0) 'Custom margin applied to fixed page'
                Assert ([Math]::Abs($layout[$index].paper_width - $pages[$index].width*100/72) -lt .01) 'Spool paper width changed'
                Assert ([Math]::Abs($layout[$index].paper_height - $pages[$index].height*100/72) -lt .01) 'Spool paper height changed'
                if ($case -eq 'notes') {
                    Assert ($layout[$index].notes -eq 1) 'Note was lost'
                    Assert ($layout[$index].note_left -eq ($index -eq 0)) 'Duplex note side changed'
                }
                if ($case -ne 'notes') {
                    Assert ($image.GetPixel(5,5).R -eq 255 -and $image.GetPixel(5,5).G -eq 0) 'Edge content was moved'
                    Assert ($image.GetPixel($image.Width-5,$image.Height-5).G -eq 0) 'Bottom edge content was moved'
                }
            }
        } finally { $image.Dispose() }
    }
}
foreach ($index in 1..2) {
    $name = 'page-{0:D5}.png' -f $index
    Assert ((Get-FileHash (Join-Path $directory "original\$name")).Hash -eq (Get-FileHash (Join-Path $directory "custom\$name")).Hash) 'Fixed-page output depends on custom page settings'
}
Write-Output "PASS: mixed page sizes/orientations, original edges, ignored custom settings, notes, and flow margins. Artifacts: $directory"
