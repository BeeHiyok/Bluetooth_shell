package com.bshell.sender.miuix.session

/**
 * Builds the command sent to the connected device to start Codex.
 *
 * The command intentionally contains no model, sandbox, or approval settings
 * beyond the explicit high-risk switch. Those settings remain owned by the
 * remote Codex installation.
 */
class CodexCommandBuilder(private val remoteShell: String = "") {

    /**
     * Return a shell command. A blank directory means that Codex inherits the
     * current directory of the remote shell.
     *
     * @throws IllegalArgumentException when the directory cannot be safely
     * quoted for the remote shell.
     */
    fun build(projectDirectory: String = "", dangerouslyBypass: Boolean = false): String {
        val directory = projectDirectory.trim()
        validateDirectory(directory)

        val parts = mutableListOf("codex")
        if (directory.isNotEmpty()) {
            parts += "--cd"
            parts += quoteDirectory(directory)
        }
        if (dangerouslyBypass) {
            parts += "--dangerously-bypass-approvals-and-sandbox"
        }
        return parts.joinToString(" ")
    }

    /** Descriptive alias for callers that prefer the operation's full name. */
    fun buildCommand(projectDirectory: String = "", dangerouslyBypass: Boolean = false): String =
        build(projectDirectory, dangerouslyBypass)

    private fun validateDirectory(directory: String) {
        require('\u0000' !in directory) { "project directory contains NUL" }
        require('\n' !in directory && '\r' !in directory) {
            "project directory contains a newline"
        }
        if (shellKind() == ShellKind.CMD) {
            // cmd expands these characters even in a quoted argument. Refuse
            // them instead of making a path look safe while changing its value.
            require(directory.none { it in CMD_UNSAFE }) {
                "project directory contains a cmd.exe metacharacter"
            }
        }
    }

    private fun quoteDirectory(directory: String): String = when (shellKind()) {
        ShellKind.CMD -> "\"$directory\""
        ShellKind.POWERSHELL -> "'${directory.replace("'", "''")}'"
        ShellKind.POSIX -> "'${directory.replace("'", "'\\''")}'"
    }

    private fun shellKind(): ShellKind {
        val shell = remoteShell.trim().lowercase()
        return when {
            shell.contains("cmd.exe") || shell == "cmd" -> ShellKind.CMD
            shell.contains("powershell") || shell.contains("pwsh") -> ShellKind.POWERSHELL
            else -> ShellKind.POSIX
        }
    }

    private enum class ShellKind { CMD, POWERSHELL, POSIX }

    companion object {
        /** Convenience form for callers that do not need to retain a builder. */
        fun build(
            remoteShell: String,
            projectDirectory: String = "",
            dangerouslyBypass: Boolean = false,
        ): String = CodexCommandBuilder(remoteShell).build(projectDirectory, dangerouslyBypass)

        private val CMD_UNSAFE = setOf(
            '%', '!', '^', '&', '|', '<', '>', '(', ')', '"',
        )
    }
}
