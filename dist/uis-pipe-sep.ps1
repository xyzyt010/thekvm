# Vertical-bar separators for the three alt UIs: replace " - ", " – ",
# " — " and " · " with " | " inside double-quoted string literals only.
# Skips full-line // comments and C block-comment lines.
$files = @()
foreach ($d in @('uis/alt-a', 'uis/alt-b')) {
    $files += Get-ChildItem "$PWD/$d/ui/*.slint", "$PWD/$d/src/*.rs" -File | ForEach-Object { $_.FullName }
}
$files += Get-ChildItem "$PWD/uis/lvgl/src/*.c", "$PWD/uis/lvgl/src/*.h" -File | ForEach-Object { $_.FullName }

$evaluator = [System.Text.RegularExpressions.MatchEvaluator] {
    param($m)
    $v = $m.Value
    # Never touch Slint template arithmetic \{... explicitly left as-is:
    # our patterns need spaces around the dash, templates using " - " for
    # subtraction inside \{ } are possible, so protect those spans.
    $parts = [regex]::Split($v, '(\{[^}]*\})')
    for ($i = 0; $i -lt $parts.Count; $i += 2) {
        $parts[$i] = $parts[$i].Replace(' — ', ' | ').Replace(' – ', ' | ').Replace(' · ', ' | ').Replace(' - ', ' | ')
    }
    -join $parts
}
foreach ($path in $files) {
    $lines = [System.IO.File]::ReadAllLines($path)
    $changed = 0
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $t = $lines[$i].TrimStart()
        if ($t.StartsWith('//') -or $t.StartsWith('*') -or $t.StartsWith('/*')) { continue }
        $new = [regex]::Replace($lines[$i], '"(?:\\.|[^"\\])*"', $evaluator)
        if ($new -ne $lines[$i]) { $changed++; $lines[$i] = $new }
    }
    if ($changed -gt 0) {
        [System.IO.File]::WriteAllLines($path, $lines, [System.Text.UTF8Encoding]::new($false))
        "$path : $changed lines"
    }
}
"done"
