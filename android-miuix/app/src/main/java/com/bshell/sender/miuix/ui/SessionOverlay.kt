package com.bshell.sender.miuix.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.bshell.sender.R
import com.bshell.sender.miuix.session.RateEstimator
import com.bshell.sender.miuix.session.SessionCenter
import com.bshell.sender.miuix.session.SessionInfo
import kotlinx.coroutines.delay
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.theme.MiuixTheme
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * **会话 / 历史**覆盖层（键区第 3 排那颗「会话」键的落点 ✓）。
 *
 * 两块，用顶部两颗页签切（仿设置页「文件传输通道」那排的写法 ✓ 不引入新组件 ✓）：
 *
 * 1. **在线会话**：`SESSION_LIST` 那份列表 ✓ —— 短 id / 身份 / 尺寸 / 最后活动 / 占用 /
 *    是不是当前 ✓，每项四个动作：附着 · 结束 · 清理日志 · 看历史 ✓
 * 2. **历史输出**（只读）：执行端的日志文件 ✓ —— 走**现成的文件通道**分块拉 ✓
 *    可以滚动、可以长按选字复制 ✓（`SelectionContainer` ✓），也可以一键「复制全部」✓
 *
 * ⚠️ **为什么不做 LazyColumn** ✗：这个工程里一个 `LazyColumn` 先例都没有 ✓
 * （列表全是 `verticalScroll + forEach` ✓ 见 `TransferPage` / `SettingsPage` ✓）——
 * 在线会话最多几十条 ✓ 历史文本是**一段一段追加**的 ✓ 用不着懒加载 ✓
 * 长文本那条真正要防的是"一次拉一个几百 MB 的日志" ✓ 那是**分块 + 加载更多**解决的 ✓
 * （见 [SessionCenter.historyLoadMore] ✓）。
 */
@Composable
internal fun SessionHistoryScreen(
    sessions: SessionCenter,
    onClose: () -> Unit,
) {
    // 页签状态**不在**这里 ✗ —— 它住在 `SessionCenter.overlayTab` ✓：
    // 会话行里那颗「看历史」要顺手切到历史页签 ✓，而那个按钮和这排页签不在同一个 composable 里 ✓
    val tab = sessions.overlayTab

    // 返回键先关覆盖层 ✓（不然一按返回就跳回「连接设置」页签 ✗ 不直观 ✓）
    androidx.activity.compose.BackHandler(enabled = true) { onClose() }

    Column(Modifier.fillMaxSize()) {
        SmallTopAppBar(
            title = stringResource(R.string.sess_title),
            actions = {
                Text(
                    stringResource(R.string.sess_close),
                    modifier = Modifier.clickable(onClick = onClose).padding(horizontal = 12.dp),
                    style = MiuixTheme.textStyles.button,
                )
            },
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            TabPill(
                stringResource(R.string.sess_tab_live),
                tab == SessionCenter.TAB_LIVE,
                Modifier.weight(1f),
            ) { sessions.selectOverlayTab(SessionCenter.TAB_LIVE) }
            TabPill(
                stringResource(R.string.sess_tab_history),
                tab == SessionCenter.TAB_HISTORY,
                Modifier.weight(1f),
            ) { sessions.selectOverlayTab(SessionCenter.TAB_HISTORY) }
        }
        if (tab == SessionCenter.TAB_LIVE) LiveTab(sessions) else HistoryTab(sessions)
    }
}

// ---------------------------------------------------------------------------
// 页签一：在线会话
// ---------------------------------------------------------------------------

/**
 * ⚠️ 是 `ColumnScope` 的扩展 ✗ —— 里面用了 `Modifier.weight(1f)` ✓
 * 那个修饰符只在 `ColumnScope` / `RowScope` 里存在 ✓（普通 composable 里用不了 ✓）。
 */
@Composable
private fun ColumnScope.LiveTab(sessions: SessionCenter) {
    val scroll = rememberScrollState()
    Column(
        Modifier
            .fillMaxWidth()
            .weight(1f)
            .verticalScroll(scroll)
            .padding(horizontal = 12.dp),
    ) {
        // ---- 协议侧到底接上了没有：**必须说清楚** ✗（空列表会被当成"执行端没有会话"✓）----
        if (!sessions.apiAvailable) {
            OverlayNote(
                text = stringResource(R.string.sess_unavailable),
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
        }

        // ---- 当前附着 ----
        OverlaySectionTitle(stringResource(R.string.sess_tab_live))
        OverlayCard {
            Text(
                text = if (sessions.currentId.isBlank()) {
                    stringResource(R.string.sess_no_current_line)
                } else {
                    stringResource(R.string.sess_current_line, sessions.titleOf(sessions.currentId))
                },
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                style = MiuixTheme.textStyles.footnote1,
                color = MiuixTheme.colorScheme.onSurface,
            )
            if (sessions.attachBusy) {
                OverlayNote(
                    stringResource(R.string.sess_waiting),
                    MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OverlayButton(stringResource(R.string.sess_refresh)) { sessions.refreshSessions() }
                OverlayButton(stringResource(R.string.sess_new)) { sessions.openNewPanel() }
                OverlayButton(stringResource(R.string.sess_detach)) { sessions.detach() }
                if (sessions.currentId.isNotBlank()) {
                    OverlayButton(stringResource(R.string.sess_forget)) { sessions.forgetCurrent() }
                }
            }
            Text(
                text = stringResource(R.string.sess_usage_hint),
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
        }

        // ---- 新建会话：身份 + 尺寸，建好之后自动切过去 ----
        // 整块面板的展开 / 收起带动画（进 standard 档、收 fast 档 ✓）——
        // 读的还是 sessions.newPanelOpen 那一个状态 ✓，什么时候开合一个字没动 ✓
        AnimatedVisibility(
            visible = sessions.newPanelOpen,
            enter = fadeIn(standardTween()) + expandVertically(standardTween()),
            exit = fadeOut(fastTween()) + shrinkVertically(fastTween()),
        ) {
            NewSessionPanel(sessions)
        }

        // ---- 状态 / 报错 ----
        sessions.listError?.let { OverlayNote(it, ERROR_COLOR) }
        sessions.listNotice?.let { OverlayNote(it, MiuixTheme.colorScheme.primary) }

        // ---- 确认条（结束 / 清理都是**不可逆**的 ✓ 所以两步走 ✓）----
        sessions.pendingKill?.let { id ->
            OverlayConfirm(
                text = stringResource(R.string.sess_confirm_kill, sessions.titleOf(id)),
                onYes = { sessions.kill(id) },
                onNo = { sessions.cancelConfirm() },
            )
        }
        sessions.pendingClear?.let { id ->
            OverlayConfirm(
                text = stringResource(R.string.sess_confirm_clear, sessions.titleOf(id)),
                onYes = { sessions.clearLog(id) },
                onNo = { sessions.cancelConfirm() },
            )
        }

        // ---- 列表 ----
        when {
            sessions.listBusy -> OverlayNote(
                stringResource(R.string.sess_waiting),
                MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )

            sessions.sessions.isEmpty() -> OverlayNote(
                stringResource(R.string.sess_empty),
                MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )

            else -> sessions.sessions.sortedByDescending { it.id == sessions.currentId }.forEach { info ->
                key(info.id) {
                    SessionRow(sessions = sessions, info = info)
                    Spacer(Modifier.height(6.dp))
                }
            }
        }
        Spacer(Modifier.height(20.dp))
    }
}

@Composable
private fun NewSessionPanel(sessions: SessionCenter) {
    OverlayCard {
        Text(
            text = stringResource(R.string.sess_new_hint),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        // 身份：与连接设置页那三个一致 ✓（默认跟随当前连接 ✓ 由 openNewPanel 填好 ✓）
        Text(
            text = stringResource(R.string.sess_new_identity),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            listOf(
                SessionInfo.ELEVATE_NORMAL to stringResource(R.string.elevate_short_none),
                SessionInfo.ELEVATE_ROOT to stringResource(R.string.elevate_short_root),
                SessionInfo.ELEVATE_SHIZUKU to stringResource(R.string.elevate_short_shizuku),
            ).forEach { (value, label) ->
                TabPill(
                    label = label,
                    selected = sessions.newElevate == value,
                    modifier = Modifier.weight(1f),
                ) { sessions.pickNewElevate(value) }
            }
        }
        // 名称（可选 ✓ 留空就不起名 ⇒ 列表里只显示短 id ✓ 纯本地 ✓）
        Text(
            text = stringResource(R.string.sess_new_name),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        BasicTextField(
            value = sessions.newName,
            onValueChange = { sessions.updateNewName(it) },
            singleLine = true,
            textStyle = TextStyle(fontSize = 14.sp),
            cursorBrush = SolidColor(MiuixTheme.colorScheme.primary),
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
        )
        // 尺寸：列 × 行（默认跟随当前终端 ✓）
        Text(
            text = stringResource(R.string.sess_new_size),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            SizeField(
                label = stringResource(R.string.sess_new_cols),
                value = sessions.newCols,
                onValue = { sessions.updateNewCols(it) },
            )
            SizeField(
                label = stringResource(R.string.sess_new_rows),
                value = sessions.newRows,
                onValue = { sessions.updateNewRows(it) },
            )
        }
        // ★ 2026-10-07（用户要求：凭据可选、创建时选）★
        //   就在这里选：**创建会话的时候**决定这条会话要不要凭据 ✓
        //   默认"要"（与以前完全一样 ✓）—— 凭据是安全特性 ✓
        //   默认必须落在安全的那一侧 ✓ 用户要"多设备共用"时显式点一下 ✓。
        Text(
            text = stringResource(R.string.sess_new_open),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            // 用与身份那三个一致的 TabPill ✓ 视觉统一 ✓
            // "要凭据" 在前（默认 ✓），"不要凭据"在后 ✓
            TabPill(
                label = stringResource(R.string.sess_new_open_off_short),
                selected = !sessions.newOpen,
                modifier = Modifier.weight(1f),
            ) { sessions.pickNewOpen(false) }
            TabPill(
                label = stringResource(R.string.sess_new_open_on_short),
                selected = sessions.newOpen,
                modifier = Modifier.weight(1f),
            ) { sessions.pickNewOpen(true) }
        }
        // 如实说清当前选择意味着什么 ✓（安全相关的事不能只靠一个开关名 ✓）
        OverlayNote(
            stringResource(
                if (sessions.newOpen) R.string.sess_new_open_on else R.string.sess_new_open_off,
            ),
            MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        sessions.newError?.let { OverlayNote(it, ERROR_COLOR) }
        if (sessions.newBusy) {
            OverlayNote(
                stringResource(R.string.sess_new_busy),
                MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
        }
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OverlayButton(stringResource(R.string.sess_new_confirm)) { sessions.confirmNewSession() }
            OverlayButton(stringResource(R.string.sess_new_cancel)) { sessions.closeNewPanel() }
        }
    }
}

/** 尺寸输入框（只收数字 ✓ 空串时把 0 交给上层，由上层夹取 ✓）。 */
@Composable
private fun SizeField(label: String, value: Int, onValue: (Int) -> Unit) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text(
            text = label,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        BasicTextField(
            value = value.toString(),
            onValueChange = { text ->
                val digits = text.filter { it.isDigit() }.take(4)
                onValue(digits.toIntOrNull() ?: 0)
            },
            singleLine = true,
            textStyle = TextStyle(fontSize = 14.sp, fontFamily = FontFamily.Monospace),
            cursorBrush = SolidColor(MiuixTheme.colorScheme.primary),
            modifier = Modifier.width(56.dp),
        )
    }
}

@Composable
private fun SessionRow(sessions: SessionCenter, info: SessionInfo) {
    val current = info.id == sessions.currentId
    val name = sessions.nameOf(info.id)
    // 改名是这一行自己的界面状态 ✓（不改 SessionCenter 的任何会话字段 ✓ 也不碰会话本身 ✓）
    var renaming by remember(info.id) { mutableStateOf(false) }
    var draft by remember(info.id) { mutableStateOf("") }
    OverlayCard {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    text = sessions.titleOf(info.id),
                    style = MiuixTheme.textStyles.footnote1,
                    color = MiuixTheme.colorScheme.onSurface,
                )
                if (name.isNotEmpty() && !sessions.nameIsShared(info.id)) {
                    Text(
                        text = stringResource(R.string.sess_name_local_tag),
                        style = MiuixTheme.textStyles.footnote2,
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    )
                }
            }
            if (current) {
                Text(
                    stringResource(R.string.sess_current_tag),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.primary,
                )
            }
            if (info.attached && !current) {
                Text(
                    stringResource(R.string.sess_attached_tag),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }
        }
        // ---- 改名（就地展开 ✓ 默认填当前名称 ✓ 清空并保存 = 删掉别名 ✓）----
        // 原来的单个 if (renaming) 换成 AnimatedVisibility：展开 / 收起带
        // 「淡入淡出 + 高度过渡」✓（进 standard 档、收 fast 档 ⇒ 收起约 150 毫秒 ✓）
        // renaming 什么时候读、什么时候写一个字没动 ✓ 改名 / 保存 / 取消逻辑原样 ✓
        AnimatedVisibility(
            visible = renaming,
            enter = fadeIn(standardTween()) + expandVertically(standardTween()),
            exit = fadeOut(fastTween()) + shrinkVertically(fastTween()),
        ) {
            Column(Modifier.fillMaxWidth()) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        text = stringResource(R.string.sess_rename_hint),
                        style = MiuixTheme.textStyles.footnote2,
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    )
                    BasicTextField(
                        value = draft,
                        // 按**字符数**限制 ✓（中文一个字算一个 ✓ 与后端清洗同一个上限 ✓）
                        onValueChange = { draft = sessions.sanitizeNameInput(it) },
                        singleLine = true,
                        textStyle = TextStyle(fontSize = 14.sp),
                        cursorBrush = SolidColor(MiuixTheme.colorScheme.primary),
                        modifier = Modifier.weight(1f),
                    )
                }
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OverlayButton(stringResource(R.string.sess_rename_save)) {
                        sessions.rename(info.id, draft)
                        renaming = false
                    }
                    OverlayButton(stringResource(R.string.sess_new_cancel)) { renaming = false }
                }
            }
        }
        OverlayInfoRow(stringResource(R.string.sess_field_identity), identityLabel(info.elevate))
        OverlayInfoRow(
            stringResource(R.string.sess_field_size),
            if (info.cols > 0 && info.rows > 0) "${info.cols}×${info.rows}" else stringResource(R.string.sess_none),
        )
        OverlayInfoRow(stringResource(R.string.sess_field_activity), clock(info.lastActivityMs))
        OverlayInfoRow(
            stringResource(R.string.sess_field_usage),
            stringResource(
                R.string.sess_usage_value,
                RateEstimator.humanSize(info.logBytes),
                RateEstimator.humanSize(info.ringBytes),
            ),
        )
        Text(
            text = stringResource(R.string.sess_log_path, sessions.logPathOf(info.id)),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OverlayButton(if (current) stringResource(R.string.sess_reattach) else stringResource(R.string.sess_attach)) {
                sessions.attach(info.id)
            }
            OverlayButton(stringResource(R.string.sess_rename)) {
                draft = name                       // 默认填当前名称 ✓（没名字就是空 ✓）
                renaming = !renaming
            }
            OverlayButton(stringResource(R.string.sess_kill)) { sessions.askKill(info.id) }
            OverlayButton(stringResource(R.string.sess_clear_log)) { sessions.askClear(info.id) }
            OverlayButton(stringResource(R.string.sess_view_history)) { sessions.openHistory(info.id) }
        }
    }
}

// ---------------------------------------------------------------------------
// 页签二：历史输出（只读）
// ---------------------------------------------------------------------------

@Composable
private fun ColumnScope.HistoryTab(sessions: SessionCenter) {
    val context = LocalContext.current
    val scroll = rememberScrollState()
    // 追加时跟着到底、重新载入时回顶部 ✓（判据：新文本是不是以旧文本开头 ✓）
    var previous by remember { mutableStateOf("") }
    var copied by remember { mutableStateOf(false) }

    LaunchedEffect(sessions.historyText) {
        val text = sessions.historyText
        when {
            text.isEmpty() -> Unit
            previous.isEmpty() || !text.startsWith(previous) -> scroll.scrollTo(0)
            text.length > previous.length -> {
                // 刚追加完的那一帧还没量好高度 ✗ → 等一拍再到底 ✓（否则停在旧的末尾 ✓）
                delay(60)
                scroll.scrollTo(scroll.maxValue)
            }
        }
        previous = text
    }

    Column(Modifier.fillMaxWidth().weight(1f)) {
        // ---- 手输：会话 id 或执行端文件路径 ✓（协议侧没接上时这是唯一的入口 ✓ 而且照样能用 ✓）----
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                Modifier
                    .weight(1f)
                    .height(38.dp)
                    .background(Color(0x14808080), shape = RoundedCornerShape(8.dp))
                    .padding(horizontal = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
                    if (sessions.historyQuery.isEmpty()) {
                        Text(
                            stringResource(R.string.sess_manual_hint),
                            style = MiuixTheme.textStyles.footnote2,
                            color = Color(0xFF909090),
                        )
                    }
                    BasicTextField(
                        value = sessions.historyQuery,
                        onValueChange = { sessions.historyQuery = it },
                        singleLine = true,
                        textStyle = TextStyle(
                            fontSize = 14.sp,
                            fontFamily = FontFamily.Monospace,
                            color = MiuixTheme.colorScheme.onSurface,
                        ),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }
            OverlayButton(stringResource(R.string.sess_manual_action)) { sessions.openHistoryQuery() }
        }
        Text(
            text = stringResource(R.string.sess_manual_label),
            modifier = Modifier.padding(horizontal = 12.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Text(
            text = stringResource(R.string.sess_history_hint, SessionInfo.DEFAULT_LOG_PATTERN.replace("%s", "<id>")),
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )

        // ---- 动作 ----
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OverlayButton(stringResource(R.string.sess_reload)) { sessions.historyReload() }
            OverlayButton(stringResource(R.string.sess_load_tail)) { sessions.historyLoadTail() }
            OverlayButton(stringResource(R.string.sess_load_more)) { sessions.historyLoadMore() }
            if (sessions.historyBusy) {
                OverlayButton(stringResource(R.string.sess_stop)) { sessions.historyStop() }
            }
            OverlayButton(stringResource(R.string.sess_copy_all)) {
                copyAll(context, sessions.historyText)
                copied = true
            }
        }

        // ---- 状态 ----
        Text(
            text = if (sessions.historyPath.isBlank()) {
                stringResource(R.string.sess_history_choose)
            } else {
                stringResource(
                    R.string.sess_status,
                    sessions.historyTitle,
                    sessions.historyText.length.toString(),
                    RateEstimator.humanSize(sessions.historyTotal),
                    sessions.historyNextOffset,
                )
            },
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        if (copied) {
            OverlayNote(stringResource(R.string.sess_copied), MiuixTheme.colorScheme.primary)
        }
        sessions.historyError?.let { OverlayNote(it, ERROR_COLOR) }
        sessions.historyNotice?.let { OverlayNote(it, MiuixTheme.colorScheme.onSurfaceVariantSummary) }

        // ---- 正文：只读、可滚、可长按选字复制 ✓ ----
        Column(
            Modifier
                .fillMaxWidth()
                .weight(1f)
                .verticalScroll(scroll)
                .padding(horizontal = 12.dp, vertical = 6.dp),
        ) {
            if (sessions.historyText.isEmpty()) {
                Text(
                    stringResource(R.string.sess_history_empty_body),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            } else {
                SelectionContainer {
                    Text(
                        text = sessions.historyText,
                        style = TextStyle(fontSize = 12.sp, fontFamily = FontFamily.Monospace),
                        color = MiuixTheme.colorScheme.onSurface,
                    )
                }
            }
            Spacer(Modifier.height(24.dp))
        }
    }
}

// ---------------------------------------------------------------------------
// 零件（本文件私有 ✓ —— 别的页面里那些同名小件都是 `private in file` ✗ 跨文件用不了 ✓）
// ---------------------------------------------------------------------------

private val ERROR_COLOR = Color(0xFFD9534F)

@Composable
private fun TabPill(label: String, selected: Boolean, modifier: Modifier = Modifier, onClick: () -> Unit) {
    // ★ 选中态补上颜色过渡：底色与文字色都用 Motion 的 fast 档（150 毫秒）平滑切 ✓
    //   目标色与原来逐字一致（selected 还是那个条件 ✓），点击行为 / 高度 / 圆角一个没动 ✓
    val pillColor by animateColorAsState(
        targetValue = if (selected) MiuixTheme.colorScheme.primary else Color(0x14808080),
        animationSpec = fastTween(),
        label = "tabPillBackground",
    )
    val pillTextColor by animateColorAsState(
        targetValue = if (selected) Color.White else MiuixTheme.colorScheme.onSurface,
        animationSpec = fastTween(),
        label = "tabPillText",
    )
    Box(
        modifier
            .height(36.dp)
            .background(pillColor, RoundedCornerShape(9.dp))
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            label,
            style = MiuixTheme.textStyles.footnote2,
            color = pillTextColor,
        )
    }
}

@Composable
private fun OverlaySectionTitle(title: String) {
    Text(
        text = title,
        modifier = Modifier.padding(horizontal = 4.dp, vertical = 6.dp),
        style = MiuixTheme.textStyles.footnote2,
        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
    )
}

@Composable
private fun OverlayCard(content: @Composable () -> Unit) {
    Column(
        Modifier
            .fillMaxWidth()
            .background(MiuixTheme.colorScheme.surfaceContainer, RoundedCornerShape(12.dp))
            .padding(vertical = 4.dp),
    ) {
        content()
    }
}

@Composable
private fun OverlayInfoRow(label: String, value: String) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            modifier = Modifier.weight(1f),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Text(
            text = value,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurface,
        )
    }
}

@Composable
private fun OverlayButton(label: String, onClick: () -> Unit) {
    Box(
        Modifier
            .background(Color(0x14808080), RoundedCornerShape(9.dp))
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 6.dp),
    ) {
        Text(label, style = MiuixTheme.textStyles.footnote2, color = MiuixTheme.colorScheme.onSurface)
    }
}

@Composable
private fun OverlayNote(text: String, color: Color) {
    Text(
        text = text,
        modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
        style = MiuixTheme.textStyles.footnote2,
        color = color,
    )
}

@Composable
private fun OverlayConfirm(text: String, onYes: () -> Unit, onNo: () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(vertical = 4.dp)) {
        Text(
            text = text,
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
            style = MiuixTheme.textStyles.footnote1,
            color = MiuixTheme.colorScheme.onSurface,
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OverlayButton(stringResource(R.string.sess_confirm_yes), onYes)
            OverlayButton(stringResource(R.string.miuix_cancel), onNo)
        }
    }
}

@Composable
private fun identityLabel(elevate: Int): String = when (elevate) {
    SessionInfo.ELEVATE_ROOT -> "root"
    SessionInfo.ELEVATE_SHIZUKU -> "Shizuku"
    else -> stringResource(R.string.sess_identity_normal)
}

/** 最后活动：**本地时区的钟点** ✓ —— 不做"3 分钟前"那种相对时间（那要按语言造词 ✓ 不值当 ✓）。 */
private fun clock(ms: Long): String {
    if (ms <= 0L) return "—"
    return runCatching {
        SimpleDateFormat("MM-dd HH:mm:ss", Locale.getDefault()).format(Date(ms))
    }.getOrDefault("—")
}

private fun copyAll(context: Context, text: String) {
    if (text.isEmpty()) return
    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
    runCatching { cm.setPrimaryClip(ClipData.newPlainText("bsh-session-log", text)) }
}
