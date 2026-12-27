package com.bshell.sender.miuix.ui

import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.TweenSpec
import androidx.compose.animation.core.tween

/**
 * 动效时长与缓动的唯一出处 —— 界面里所有动画的时长都从这里取。
 *
 * 为什么要单独一个文件：以前每个页面各写各的 tween(200)、tween(160)，
 * 改一个手感就得满工程找 ✗ 现在写死的毫秒数只允许出现在这个文件里 ✓
 * 改一处就能全站统一 ✓。
 *
 * 两档：
 *   fast     = 150 毫秒 —— 小反馈（页签换色、进度条、提示条淡入）
 *   standard = 250 毫秒 —— 整块面板的进出场（覆盖层、文件浏览器、改名区展开）
 * 两档都走 FastOutSlowInEasing，观感一致（起手柔和、收尾柔和）✓。
 *
 * 泛型 T 是刻意的：同一个辅助函数既能给 fadeIn（Float）、
 * animateColorAsState（Color）用，也能给 expandVertically（IntSize）、
 * slideInHorizontally（IntOffset）用 —— 类型由编译器按期望类型推断，
 * 调用方原样写 fastTween() 就行，不用改写也不用新造一堆同名函数。
 */
fun <T> fastTween(): TweenSpec<T> = tween(FAST_MS, easing = FastOutSlowInEasing)

fun <T> standardTween(): TweenSpec<T> = tween(STANDARD_MS, easing = FastOutSlowInEasing)

/** 快档：150 毫秒。 */
private const val FAST_MS = 150

/** 标准档：250 毫秒。 */
private const val STANDARD_MS = 250
