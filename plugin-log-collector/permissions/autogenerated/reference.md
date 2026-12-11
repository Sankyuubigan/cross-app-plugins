## Default Permission

Default permissions for the logs plugin.

#### This default permission set includes the following:

- `allow-get-last-logs-path`
- `allow-get-log-file-path`
- `allow-read-log-tail`
- `allow-log-frontend-event`
- `allow-track-event`
- `allow-track-error`
- `allow-dump-frontend-error`
- `allow-set-reporting-enabled`
- `allow-save-logs-file`
- `allow-share-logs-file`
- `allow-share-text-file`
- `allow-logs-share-supported`

## Permission Table

<table>
<tr>
<th>Identifier</th>
<th>Description</th>
</tr>


<tr>
<td>

`plugin-log-collector:allow-dump-frontend-error`

</td>
<td>

Enables the dump_frontend_error command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-dump-frontend-error`

</td>
<td>

Denies the dump_frontend_error command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-get-last-logs-path`

</td>
<td>

Enables the get_last_logs_path command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-get-last-logs-path`

</td>
<td>

Denies the get_last_logs_path command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-get-log-file-path`

</td>
<td>

Enables the get_log_file_path command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-get-log-file-path`

</td>
<td>

Denies the get_log_file_path command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-log-frontend-event`

</td>
<td>

Enables the log_frontend_event command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-log-frontend-event`

</td>
<td>

Denies the log_frontend_event command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-logs-share-supported`

</td>
<td>

Enables the logs_share_supported command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-logs-share-supported`

</td>
<td>

Denies the logs_share_supported command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-read-log-tail`

</td>
<td>

Enables the read_log_tail command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-read-log-tail`

</td>
<td>

Denies the read_log_tail command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-save-logs-file`

</td>
<td>

Enables the save_logs_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-save-logs-file`

</td>
<td>

Denies the save_logs_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-set-reporting-enabled`

</td>
<td>

Enables the set_reporting_enabled command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-set-reporting-enabled`

</td>
<td>

Denies the set_reporting_enabled command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-share-logs-file`

</td>
<td>

Enables the share_logs_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-share-logs-file`

</td>
<td>

Denies the share_logs_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-share-text-file`

</td>
<td>

Enables the share_text_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-share-text-file`

</td>
<td>

Denies the share_text_file command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-track-error`

</td>
<td>

Enables the track_error command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-track-error`

</td>
<td>

Denies the track_error command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-track-event`

</td>
<td>

Enables the track_event command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:deny-track-event`

</td>
<td>

Denies the track_event command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-get-last-logs-path`

</td>
<td>

Allow reading the resolved dev mirror path (test/last_logs.txt).

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-get-log-file-path`

</td>
<td>

Allow reading the resolved app log file path (king_orch.log).

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-read-log-tail`

</td>
<td>

Allow reading the tail of the current session log for the Logs panel.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-log-frontend-event`

</td>
<td>

Allow writing a frontend log line through the unified logger.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-track-event`

</td>
<td>

Allow sending an anonymized analytics event to the reporting backend.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-track-error`

</td>
<td>

Allow sending an error report to the reporting backend.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-dump-frontend-error`

</td>
<td>

Allow dumping unhandled frontend errors to crash_dump.log.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-set-reporting-enabled`

</td>
<td>

Allow toggling cloud error/analytics reporting at runtime.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-save-logs-file`

</td>
<td>

Allow writing the log text to a user-selected file path (std::fs or SAF content:// on Android).

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-share-logs-file`

</td>
<td>

Allow sharing the log text as a file via the Android system share sheet.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-share-text-file`

</td>
<td>

Allow sharing arbitrary text content as a file (name+MIME from caller) via the Android system share sheet.

</td>
</tr>

<tr>
<td>

`plugin-log-collector:allow-logs-share-supported`

</td>
<td>

Allow asking whether the platform supports system file sharing (Android only).

</td>
</tr>
</table>
