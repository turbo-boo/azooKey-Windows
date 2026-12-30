$ErrorActionPreference = 'Stop'
$models = @(
    @{ Name = 'zenz-v3-small'; File = 'zenz.gguf'; SHA256 = '501f605d088f5b988791a00ae19ed46985ed7c48144f364b2f3f1f951c9b2083' },
    @{ Name = 'zenz-v3.2-small'; File = 'zenz-v3.2-small.gguf'; SHA256 = '29c223d4c23327b80fd13ebb5ab2555057a46317997d5da391584ffbef0db673' },
    @{ Name = 'zenz-v3.2-xsmall'; File = 'zenz-v3.2-xsmall.gguf'; SHA256 = '00c64b3d318045a708d0cad5434faccab10f5481a49e6362864551fd0995fa58' },
    @{ Name = 'zenz-v3.5-xsmall'; File = 'zenz-v3.5-xsmall.gguf'; Source = 'ggml-model-Q8_0.gguf'; SHA256 = '47267b1158ef284d6b1229afd96c66ac6e1c520c41f73219792c49c9381df64b' },
    @{ Name = 'nagamochi-v1-stage2'; File = 'nagamochi-v1-stage2.gguf'; Source = 'model-Q5_K_M.gguf'; SHA256 = 'bac5d6a0e9dd3a110c51b242eb9239f278e1bf8a5747a8611de8b0af9743c05c' },
    @{ Name = 'nagamochi-v1-stage2'; File = 'nagamochi-LICENSE.txt'; Source = 'LICENSE'; SHA256 = 'c72f0661053e2584bc6a29ff3c911be558dc630706986756eeead012a74da40c' }
)
foreach ($model in $models) {
    $path = Join-Path $PSScriptRoot $model.File
    if ((Test-Path $path) -and (Get-FileHash $path).Hash -eq $model.SHA256) { continue }
    $source = if ($model.Source) { $model.Source } else { 'ggml-model-Q5_K_M.gguf' }
    $url = "https://huggingface.co/Miwa-Keita/$($model.Name)-gguf/resolve/main/$source"
    $temp = New-TemporaryFile
    try {
        Invoke-WebRequest -Uri $url -OutFile $temp.FullName
        if ((Get-FileHash $temp.FullName).Hash -ne $model.SHA256) { throw "Unexpected SHA256 for $url" }
        Move-Item $temp.FullName $path -Force
    } finally {
        if (Test-Path $temp.FullName) { Remove-Item $temp.FullName }
    }
}
