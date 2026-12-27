package com.bshell.sender.miuix.session

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class CodexCommandBuilderTest {
    @Test
    fun blankDirectoryUsesCurrentShellDirectory() {
        assertEquals("codex", CodexCommandBuilder("/bin/sh").build())
    }

    @Test
    fun posixDirectoryIsSingleQuotedAndEscaped() {
        assertEquals(
            "codex --cd '/tmp/a b' --dangerously-bypass-approvals-and-sandbox",
            CodexCommandBuilder("/bin/sh").build("/tmp/a b", dangerouslyBypass = true),
        )
        assertEquals(
            "codex --cd '/tmp/it'\\''s'",
            CodexCommandBuilder("sh").build("/tmp/it's"),
        )
    }

    @Test
    fun powershellDirectoryEscapesSingleQuotes() {
        assertEquals(
            "codex --cd 'C:\\Users\\A''B\\Project Folder'",
            CodexCommandBuilder("PowerShell.exe").build("C:\\Users\\A'B\\Project Folder"),
        )
    }

    @Test
    fun cmdDirectoryIsDoubleQuoted() {
        assertEquals(
            "codex --cd \"C:\\Project Folder\"",
            CodexCommandBuilder("cmd.exe").build("C:\\Project Folder"),
        )
    }

    @Test
    fun unsafeDirectoryIsRejected() {
        assertThrows(IllegalArgumentException::class.java) {
            CodexCommandBuilder("cmd.exe").build("C:\\work&drop")
        }
        assertThrows(IllegalArgumentException::class.java) {
            CodexCommandBuilder("/bin/sh").build("/tmp/bad\npath")
        }
        assertThrows(IllegalArgumentException::class.java) {
            CodexCommandBuilder("/bin/sh").build("/tmp/bad\u0000path")
        }
    }
}
