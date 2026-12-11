<?php
// Starts the local bridge when the Studio is opened through Laragon (http://localhost/...).
// Access is limited to this computer by .htaccess; refuse other callers here too.
$remote = $_SERVER['REMOTE_ADDR'] ?? '';
if (!in_array($remote, ['127.0.0.1', '::1'], true)) {
    http_response_code(403);
    exit;
}

header('Content-Type: application/json; charset=utf-8');
header('Cache-Control: no-store');

$fp = @fsockopen('127.0.0.1', 19847, $errno, $errstr, 0.25);
if ($fp) {
    fclose($fp);
    echo json_encode(['running' => true]);
    exit;
}

// Prefer the Rust backend (same as Cobra Audio.exe); fall back to Node + server.js.
$backend = null;
foreach ([__DIR__ . '\\desktop-rust\\target\\release\\cobra-backend.exe', __DIR__ . '\\bin\\cobra-backend.exe'] as $candidate) {
    if (file_exists($candidate)) {
        $backend = $candidate;
        break;
    }
}

if ($backend !== null) {
    $cmd = 'start /B "" "' . $backend . '" > NUL 2>&1';
} else {
    $nodePath = 'D:\\Device\\Apps_mini\\node.js\\node.exe';
    if (!file_exists($nodePath)) {
        $nodePath = 'node';
    }
    $cmd = 'start /B "" "' . $nodePath . '" "' . __DIR__ . '\\server.js" > NUL 2>&1';
}
pclose(popen($cmd, 'r'));

usleep(600000);
echo json_encode(['running' => true, 'spawned' => true]);
