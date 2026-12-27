package com.bshell.sender.miuix.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.bshell.sender.R
import com.bshell.sender.miuix.session.CodexStartResult
import com.bshell.sender.miuix.session.TerminalSession
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.theme.MiuixTheme

/** Full-page launch panel for the explicit Codex entry point. */
@Composable
fun CodexLaunchPanel(
    session: TerminalSession,
    onClose: () -> Unit,
) {
    var projectDirectory by remember { mutableStateOf(session.loadCodexProjectDirectory()) }
    var dangerouslyBypass by remember { mutableStateOf(false) }
    var confirmingBypass by remember { mutableStateOf(false) }

    BackHandler(onBack = onClose)

    Column(
        Modifier
            .fillMaxSize()
            .background(MiuixTheme.colorScheme.surface),
    ) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                stringResource(R.string.codex_title),
                Modifier.weight(1f),
                style = MiuixTheme.textStyles.body2,
                color = MiuixTheme.colorScheme.onSurface,
            )
            Text(
                stringResource(R.string.codex_close),
                Modifier.clickable(onClick = onClose).padding(horizontal = 8.dp, vertical = 6.dp),
                style = MiuixTheme.textStyles.button,
                color = MiuixTheme.colorScheme.primary,
            )
        }

        Column(
            Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 12.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Text(
                connectionModeText(session),
                style = MiuixTheme.textStyles.body2,
                color = MiuixTheme.colorScheme.onSurface,
            )
            Text(
                stringResource(R.string.codex_project_dir_hint),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
            Box(
                Modifier
                    .fillMaxWidth()
                    .height(48.dp)
                    .background(Color(0x14808080), RoundedCornerShape(10.dp))
                    .padding(horizontal = 10.dp),
                contentAlignment = Alignment.CenterStart,
            ) {
                if (projectDirectory.isEmpty()) {
                    Text(
                        stringResource(R.string.codex_project_dir),
                        style = MiuixTheme.textStyles.footnote2,
                        color = Color(0xFF909090),
                    )
                }
                BasicTextField(
                    value = projectDirectory,
                    onValueChange = {
                        projectDirectory = it
                        // Keep the last value for this device, including an
                        // empty value which intentionally means current cwd.
                        session.saveCodexProjectDirectory(it)
                    },
                    singleLine = true,
                    textStyle = TextStyle(
                        fontSize = 14.sp,
                        color = MiuixTheme.colorScheme.onSurface,
                    ),
                    modifier = Modifier.fillMaxWidth(),
                )
            }

            ToggleRow(
                label = stringResource(R.string.codex_bypass),
                checked = dangerouslyBypass,
                onToggle = {
                    dangerouslyBypass = it
                    if (!it) confirmingBypass = false
                },
            )
            if (dangerouslyBypass) {
                Text(
                    stringResource(R.string.codex_bypass_warning),
                    style = MiuixTheme.textStyles.footnote2,
                    color = Color(0xFFD9822B),
                )
            }

            if (confirmingBypass) {
                Column(
                    Modifier
                        .fillMaxWidth()
                        .background(Color(0x22D9822B), RoundedCornerShape(12.dp))
                        .padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        stringResource(R.string.codex_confirm_body),
                        style = MiuixTheme.textStyles.body2,
                        color = MiuixTheme.colorScheme.onSurface,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        PanelButton(stringResource(R.string.codex_confirm_cancel)) {
                            confirmingBypass = false
                        }
                        PanelButton(stringResource(R.string.codex_confirm_yes)) {
                            confirmingBypass = false
                            session.startCodex(projectDirectory, dangerouslyBypass)
                        }
                    }
                }
            } else {
                PanelButton(
                    label = stringResource(R.string.codex_start),
                    enabled = session.connected && !session.codexStarting,
                ) {
                    if (dangerouslyBypass) {
                        confirmingBypass = true
                    } else {
                        session.startCodex(projectDirectory, false)
                    }
                }
            }

            if (session.codexStarting) {
                Text(
                    stringResource(R.string.codex_starting),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.primary,
                )
            }
            when (val result = session.codexStartResult) {
                is CodexStartResult.Started -> Text(
                    stringResource(R.string.codex_started),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.primary,
                )
                is CodexStartResult.Failed -> Text(
                    result.message,
                    style = MiuixTheme.textStyles.footnote2,
                    color = Color(0xFFD9534F),
                )
                null -> Unit
            }
            Spacer(Modifier.height(24.dp))
        }
    }
}

@Composable
private fun connectionModeText(session: TerminalSession): String = when {
    !session.connected -> stringResource(R.string.codex_mode_disconnected)
    session.grantedMode == TerminalSession.MODE_SHELL -> stringResource(
        R.string.codex_mode_shell,
        session.remoteShell.ifBlank { stringResource(R.string.codex_shell_unknown) },
    )
    else -> stringResource(R.string.codex_mode_exec)
}

@Composable
private fun ToggleRow(label: String, checked: Boolean, onToggle: (Boolean) -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .clickable { onToggle(!checked) }
            .padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(label, Modifier.weight(1f), style = MiuixTheme.textStyles.body2)
        Text(
            if (checked) stringResource(R.string.miuix_on) else stringResource(R.string.miuix_off),
            style = MiuixTheme.textStyles.footnote2,
            color = if (checked) MiuixTheme.colorScheme.primary
            else MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
    }
}

@Composable
private fun PanelButton(label: String, enabled: Boolean = true, onClick: () -> Unit) {
    Box(
        Modifier
            .background(
                if (enabled) MiuixTheme.colorScheme.primary else Color(0x33808080),
                RoundedCornerShape(10.dp),
            )
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 14.dp, vertical = 9.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, style = MiuixTheme.textStyles.button, color = Color.White)
    }
}
