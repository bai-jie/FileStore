# Windows 挂载冒烟测试：需要已安装 WinFsp，并用 --features winfsp 构建过程序。
# 用法：pwsh -File tests/winfsp/smoke.ps1 <filestore.exe 的路径>
param([string]$Exe = "target\release\filestore.exe")
$ErrorActionPreference = 'Stop'
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("fs-smoke-" + [guid]::NewGuid())
New-Item -ItemType Directory "$work\disk" | Out-Null
$db = "$work\fs.db"
function Fs { & $Exe --db $db @args; if ($LASTEXITCODE -ne 0) { throw "filestore $args 失败" } }
function Check($cond, $msg) { if (-not $cond) { throw "失败：$msg" } else { Write-Host "ok: $msg" } }
function Annotate($text) { Write-Host ("::error::" + ($text -replace "`r?`n", " | ")) }
# 任何位置的失败都输出成注解，再以非零退出。
trap { Annotate ("失败：" + $_.Exception.Message + " @ 第 " + $_.InvocationInfo.ScriptLineNumber + " 行"); exit 1 }

Fs fs create
Fs location add d1 --driver local-dir -c "path=$work\disk"

$log = "$work\mount.log"
$p = Start-Process $Exe -ArgumentList @("--db", $db, "mount", "X:") -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$work\mount.err"
try {
    $deadline = (Get-Date).AddSeconds(40)
    while (-not (Test-Path "X:\") -and (Get-Date) -lt $deadline) {
        if ($p.HasExited) { throw "挂载进程提前退出：$(Get-Content "$work\mount.err" -Raw)" }
        Start-Sleep -Milliseconds 300
    }
    Check (Test-Path "X:\") "盘符 X: 出现"

    Set-Content -Path X:\a.txt -Value "hello" -NoNewline
    Check ((Get-Content X:\a.txt -Raw) -eq "hello") "写入并读回小文件"

    New-Item -ItemType Directory X:\d | Out-Null
    Copy-Item X:\a.txt X:\d\b.txt
    Rename-Item X:\d\b.txt c.txt
    Check ((Get-ChildItem X:\d).Name -contains "c.txt") "建目录、复制、改名"
    Check (-not (Test-Path X:\d\b.txt)) "改名后旧名消失"

    $big = "$work\big.bin"
    $bytes = New-Object byte[] (5MB); (New-Object Random 7).NextBytes($bytes)
    [IO.File]::WriteAllBytes($big, $bytes)
    Copy-Item $big X:\big.bin
    Check ((Get-FileHash $big).Hash -eq (Get-FileHash X:\big.bin).Hash) "5 MB 文件内容一致"
    Check ((Get-Item X:\big.bin).Length -eq 5MB) "文件长度"

    Set-Content -LiteralPath "X:\中文 名.txt" -Value "x"
    Check (Test-Path "X:\中文 名.txt") "中文和空格的文件名"

    Remove-Item X:\d -Recurse
    Check (-not (Test-Path X:\d)) "递归删除目录"
    Remove-Item X:\a.txt
    Check (-not (Test-Path X:\a.txt)) "删除文件"
} catch {
    # 把原因放进 GitHub 的注解里，不登录也能读到。
    Annotate ("冒烟测试失败：" + $_.Exception.Message + " @ " + $_.InvocationInfo.ScriptLineNumber)
    foreach ($f in @("$work\mount.log", "$work\mount.err")) {
        if (Test-Path $f) { Annotate ($f + ": " + (Get-Content $f -Raw)) }
    }
    throw
} finally {
    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
}
Write-Host "全部通过"
