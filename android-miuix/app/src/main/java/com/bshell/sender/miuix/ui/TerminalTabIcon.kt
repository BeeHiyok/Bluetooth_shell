package com.bshell.sender.miuix.ui

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.path
import androidx.compose.ui.unit.dp

/**
 * 底栏「终端」那一颗图标：一个 `>_`。
 *
 * **为什么自己画，而不是从图标集里挑一个：**
 *
 * MIUIX 0.8.8 的 `miuix-icons` 里共 120 个图标（extended 包，已把 AAR 的 classes.jar
 * 解开逐个点过），**没有任何终端 / 命令行 / 控制台语义的**：最接近的是
 * `ScreenCapture` / `ScreenMirroring`（屏幕类）和 `Carrier`（运营商），语义都不对。
 *
 * **为什么不用 Termux 的那个图标：**
 *
 * Termux 是 **GPLv3**，而且它的素材许可不是标准 SPDX 标识。这个分叉要**闭源分发**，
 * 所以按方案「只照观感、自己画」—— 这里就是两条笔画，没有参考任何文件。
 *
 * 左上到右下的 `>` 加一条下划线，是所有终端图标的通用画法，不构成对某个具体作品的复制。
 */
val TerminalTabIcon: ImageVector by lazy {
    ImageVector.Builder(
        name = "TerminalTab",
        defaultWidth = 24.dp,
        defaultHeight = 24.dp,
        viewportWidth = 24f,
        viewportHeight = 24f,
    ).apply {
        // 尖括号：左上 → 中 → 左下
        path(
            fill = SolidColor(Color.Transparent),
            stroke = SolidColor(Color.White),
            strokeLineWidth = 2f,
            strokeLineCap = StrokeCap.Round,
        ) {
            moveTo(4.5f, 6.5f)
            lineTo(10.5f, 12f)
            lineTo(4.5f, 17.5f)
        }
        // 光标横线
        path(
            fill = SolidColor(Color.Transparent),
            stroke = SolidColor(Color.White),
            strokeLineWidth = 2f,
            strokeLineCap = StrokeCap.Round,
        ) {
            moveTo(12.5f, 17.5f)
            lineTo(19.5f, 17.5f)
        }
    }.build()
}
