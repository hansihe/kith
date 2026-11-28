package com.bukholm.kith

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.OpenableColumns
import android.text.format.DateFormat
import android.util.Log
import android.webkit.MimeTypeMap
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DatePicker
import androidx.compose.material3.DatePickerDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.SelectableDates
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TimeInput
import androidx.compose.material3.rememberDatePickerState
import androidx.compose.material3.rememberTimePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.unit.dp
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.mozilla.geckoview.AllowOrDeny
import org.mozilla.geckoview.Autocomplete
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.PromptDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.AlertPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.AuthPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.AutocompleteRequest
import org.mozilla.geckoview.GeckoSession.PromptDelegate.BasePrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.BeforeUnloadPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.ButtonPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.ChoicePrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.ColorPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.DateTimePrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.FilePrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.FolderUploadPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PopupPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptInstanceDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptResponse
import org.mozilla.geckoview.GeckoSession.PromptDelegate.RedirectPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.RepostConfirmPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.SharePrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.TextPrompt
import org.mozilla.geckoview.GeckoSession.PromptDelegate.ChoicePrompt.Choice
import org.mozilla.geckoview.GeckoSession.PromptDelegate.DateTimePrompt.Type as DateType
import java.io.File
import java.time.DayOfWeek
import java.time.LocalDate
import java.time.LocalDateTime
import java.time.LocalTime
import java.time.YearMonth
import java.time.temporal.IsoFields
import java.util.Locale
import java.util.UUID

/**
 * Web dialogs for one app window: GeckoView's [PromptDelegate], answered
 * with Material 3 dialogs (alert, confirm, prompt, `<select>`, date and
 * time inputs, leaving a page, sending a form again) and the system file
 * picker. Popups are allowed; the window's navigation rule then decides
 * where they open. Everything else is logged and dismissed.
 *
 * Every prompt logs a `PROMPT <type> …` line, and `PROMPT_ANSWER <type> …`
 * once answered, for e2e/check.py. Test tags double as resource ids.
 *
 * Create it in the activity's `onCreate` (it registers for activity
 * results), show [Dialogs] in its content, and call [dismissAll] when the
 * window goes away. Main thread only, like GeckoView's delegates.
 */
class WebPrompts(
    private val activity: ComponentActivity,
    /** Dialog title for alert, confirm and prompt: the app's name. */
    private val appName: () -> String,
    private val isSameOrigin: (String) -> Boolean,
) : PromptDelegate {
    /** A prompt being shown, and the result GeckoView is waiting for. */
    private class Pending(val type: String, val prompt: BasePrompt) {
        val result = GeckoResult<PromptResponse>()
        var done = false
    }

    /** Shown one at a time, oldest first. */
    private val queue = mutableStateListOf<Pending>()

    /** The file prompt waiting for the system picker. */
    private var filePending: Pending? = null

    private val picker = activity.registerForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
        ::onPicked,
    )

    private fun show(type: String, prompt: BasePrompt, detail: String): GeckoResult<PromptResponse> {
        Log.i(TAG, "PROMPT $type ${forLog(detail)}")
        val pending = track(type, prompt)
        queue.add(pending)
        return pending.result
    }

    /** Watches for the page withdrawing [prompt] (e.g. it navigated away). */
    private fun track(type: String, prompt: BasePrompt): Pending {
        val pending = Pending(type, prompt)
        prompt.delegate = object : PromptInstanceDelegate {
            override fun onPromptDismiss(prompt: BasePrompt) {
                Log.i(TAG, "PROMPT_WITHDRAWN $type")
                pending.done = true
                queue.remove(pending)
                if (filePending === pending) filePending = null
            }
        }
        return pending
    }

    private fun answer(pending: Pending, response: PromptResponse, what: String) {
        queue.remove(pending)
        if (filePending === pending) filePending = null
        if (pending.done) return
        pending.done = true
        Log.i(TAG, "PROMPT_ANSWER ${pending.type} ${forLog(what)}")
        pending.result.complete(response)
    }

    private fun dismiss(pending: Pending) = answer(pending, pending.prompt.dismiss(), "dismissed")

    /** Dismisses every open prompt: the window is going away. */
    fun dismissAll() {
        (queue.toList() + listOfNotNull(filePending)).forEach(::dismiss)
    }

    private fun unsupported(type: String, prompt: BasePrompt): GeckoResult<PromptResponse> {
        Log.w(TAG, "PROMPT $type dismissed (not supported)")
        return GeckoResult.fromValue(prompt.dismiss())
    }

    // --- PromptDelegate ------------------------------------------------------

    override fun onAlertPrompt(session: GeckoSession, prompt: AlertPrompt) =
        show("alert", prompt, oneLine(prompt.message))

    override fun onButtonPrompt(session: GeckoSession, prompt: ButtonPrompt) =
        show("confirm", prompt, oneLine(prompt.message))

    override fun onTextPrompt(session: GeckoSession, prompt: TextPrompt) =
        show("prompt", prompt, "${oneLine(prompt.message)} default=${prompt.defaultValue}")

    override fun onChoicePrompt(session: GeckoSession, prompt: ChoicePrompt): GeckoResult<PromptResponse> {
        val mode = when (prompt.type) {
            ChoicePrompt.Type.MENU -> "menu"
            ChoicePrompt.Type.MULTIPLE -> "multiple"
            else -> "single"
        }
        return show("choice", prompt, "$mode n=${flatten(prompt.choices).size}")
    }

    override fun onDateTimePrompt(session: GeckoSession, prompt: DateTimePrompt) =
        show("datetime", prompt, "${dateTypeName(prompt.type)} value=${prompt.defaultValue}")

    override fun onBeforeUnloadPrompt(session: GeckoSession, prompt: BeforeUnloadPrompt) =
        show("beforeunload", prompt, "")

    override fun onRepostConfirmPrompt(session: GeckoSession, prompt: RepostConfirmPrompt) =
        show("repost", prompt, "")

    /**
     * A popup the blocker held back (no user action). Allowed: the window
     * then gets the load as a new-window request, and its navigation rule
     * opens same-origin pages in place and sends other origins where links
     * to them go.
     */
    override fun onPopupPrompt(session: GeckoSession, prompt: PopupPrompt): GeckoResult<PromptResponse> {
        val target = prompt.targetUri.orEmpty()
        Log.i(TAG, "PROMPT popup ${forLog(target)} same_origin=${isSameOrigin(target)}")
        Log.i(TAG, "PROMPT_ANSWER popup allow")
        return GeckoResult.fromValue(prompt.confirm(AllowOrDeny.ALLOW))
    }

    override fun onFilePrompt(session: GeckoSession, prompt: FilePrompt): GeckoResult<PromptResponse> {
        val mimes = mimeTypes(prompt.mimeTypes)
        val multiple = prompt.type == FilePrompt.Type.MULTIPLE
        Log.i(TAG, "PROMPT file ${if (multiple) "multiple" else "single"} mime=$mimes capture=${prompt.capture}")
        if (prompt.type == FilePrompt.Type.FOLDER) return unsupported("file-folder", prompt)
        val pending = track("file", prompt)
        DebugHooks.filePromptAnswer(activity)?.let { uri ->
            Log.i(TAG, "PROMPT file answered by the debug hook: $uri")
            deliver(pending, listOf(uri))
            return pending.result
        }
        filePending?.let(::dismiss)
        filePending = pending
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT)
            .addCategory(Intent.CATEGORY_OPENABLE)
            .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, multiple)
        when (mimes.size) {
            0 -> intent.type = "*/*"
            1 -> intent.type = mimes.single()
            else -> intent.setType("*/*").putExtra(Intent.EXTRA_MIME_TYPES, mimes.toTypedArray())
        }
        try {
            picker.launch(intent)
        } catch (e: ActivityNotFoundException) {
            Log.e(TAG, "no file picker: $e")
            Toast.makeText(activity, "No app can pick files.", Toast.LENGTH_SHORT).show()
            dismiss(pending)
        }
        return pending.result
    }

    override fun onColorPrompt(session: GeckoSession, prompt: ColorPrompt) = unsupported("color", prompt)

    override fun onAuthPrompt(session: GeckoSession, prompt: AuthPrompt) = unsupported("auth", prompt)

    override fun onSharePrompt(session: GeckoSession, prompt: SharePrompt) = unsupported("share", prompt)

    override fun onRedirectPrompt(session: GeckoSession, prompt: RedirectPrompt) = unsupported("redirect", prompt)

    override fun onFolderUploadPrompt(session: GeckoSession, prompt: FolderUploadPrompt) =
        unsupported("folder-upload", prompt)

    override fun onLoginSave(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.LoginSaveOption>,
    ) = unsupported("login-save", request)

    override fun onLoginSelect(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.LoginSelectOption>,
    ) = unsupported("login-select", request)

    override fun onAddressSave(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.AddressSaveOption>,
    ) = unsupported("address-save", request)

    override fun onAddressSelect(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.AddressSelectOption>,
    ) = unsupported("address-select", request)

    override fun onCreditCardSave(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.CreditCardSaveOption>,
    ) = unsupported("credit-card-save", request)

    override fun onCreditCardSelect(
        session: GeckoSession,
        request: AutocompleteRequest<Autocomplete.CreditCardSelectOption>,
    ) = unsupported("credit-card-select", request)

    // --- files ---------------------------------------------------------------

    /**
     * The picker's answer. None is waiting for it when the window was
     * recreated meanwhile (after process death: the page and its prompt
     * are gone, so the file has nowhere to go).
     */
    private fun onPicked(result: ActivityResult) {
        val pending = filePending ?: run {
            Log.w(TAG, "PROMPT file picked, but no prompt is waiting (window recreated); dropped")
            return
        }
        filePending = null
        val data = result.data
        val uris = if (result.resultCode == Activity.RESULT_OK && data != null) {
            val clip = data.clipData
            if (clip != null) (0 until clip.itemCount).map { clip.getItemAt(it).uri } else listOfNotNull(data.data)
        } else {
            emptyList()
        }
        if (uris.isEmpty()) {
            dismiss(pending)
            return
        }
        deliver(pending, uris)
    }

    /**
     * Hands GeckoView copies of [uris] in the app's cache. GeckoView 158
     * only takes files it can open by path: it resolves `content:` URIs
     * through the provider's `_data` column, which most providers don't
     * fill and which points into shared storage this app can't read.
     */
    private fun deliver(pending: Pending, uris: List<Uri>) {
        val prompt = pending.prompt as FilePrompt
        activity.lifecycleScope.launch {
            val files = withContext(Dispatchers.IO) { uris.mapNotNull { copyToCache(activity, it) } }
            if (pending.done) return@launch
            if (files.isEmpty()) {
                dismiss(pending)
                return@launch
            }
            val fileUris = files.map { Uri.fromFile(it) }
            val response = if (prompt.type == FilePrompt.Type.MULTIPLE) {
                prompt.confirm(activity, fileUris.toTypedArray())
            } else {
                prompt.confirm(activity, fileUris.first())
            }
            answer(pending, response, "files=${files.map { "${it.name}:${it.length()}" }}")
        }
    }

    // --- dialogs ---------------------------------------------------------------

    /** The oldest open prompt's dialog. */
    @Composable
    fun Dialogs() {
        val pending = queue.firstOrNull() ?: return
        key(pending) {
            when (val prompt = pending.prompt) {
                is AlertPrompt -> MessageDialog(
                    pending, "prompt_alert", prompt.message,
                    confirm = "OK" to { answer(pending, prompt.dismiss(), "ok") },
                    cancel = null,
                )
                is ButtonPrompt -> MessageDialog(
                    pending, "prompt_confirm", prompt.message,
                    confirm = "OK" to { answer(pending, prompt.confirm(ButtonPrompt.Type.POSITIVE), "ok") },
                    cancel = "Cancel" to { answer(pending, prompt.confirm(ButtonPrompt.Type.NEGATIVE), "cancel") },
                )
                is TextPrompt -> TextDialog(pending, prompt)
                is ChoicePrompt -> ChoiceDialog(pending, prompt)
                is DateTimePrompt -> DateTimeDialog(pending, prompt)
                is BeforeUnloadPrompt -> MessageDialog(
                    pending, "prompt_beforeunload", "Changes you made may not be saved.",
                    title = "Leave this page?",
                    confirm = "Leave" to { answer(pending, prompt.confirm(AllowOrDeny.ALLOW), "leave") },
                    cancel = "Stay" to { answer(pending, prompt.confirm(AllowOrDeny.DENY), "stay") },
                    confirmTag = "prompt_leave",
                    dismissTag = "prompt_stay",
                )
                is RepostConfirmPrompt -> MessageDialog(
                    pending, "prompt_repost",
                    "This page sent a form. Reloading sends it again, which may repeat what it did " +
                        "(e.g. a purchase or a message).",
                    title = "Send the form again?",
                    confirm = "Send again" to { answer(pending, prompt.confirm(AllowOrDeny.ALLOW), "resend") },
                    cancel = "Cancel" to { answer(pending, prompt.confirm(AllowOrDeny.DENY), "cancel") },
                    confirmTag = "prompt_resend",
                )
                else -> LaunchedEffect(pending) { dismiss(pending) }
            }
        }
    }

    @OptIn(ExperimentalComposeUiApi::class)
    private fun dialogModifier(tag: String) = Modifier.semantics { testTagsAsResourceId = true }.testTag(tag)

    @Composable
    private fun MessageDialog(
        pending: Pending,
        tag: String,
        message: String?,
        confirm: Pair<String, () -> Unit>,
        cancel: Pair<String, () -> Unit>?,
        title: String = appName(),
        confirmTag: String = "prompt_ok",
        dismissTag: String = "prompt_cancel",
    ) {
        AlertDialog(
            onDismissRequest = { dismiss(pending) },
            modifier = dialogModifier(tag),
            title = { Text(title) },
            text = message?.takeIf { it.isNotBlank() }?.let { { Message(it) } },
            confirmButton = {
                TextButton(onClick = confirm.second, modifier = Modifier.testTag(confirmTag)) { Text(confirm.first) }
            },
            dismissButton = cancel?.let { (label, onClick) ->
                { TextButton(onClick = onClick, modifier = Modifier.testTag(dismissTag)) { Text(label) } }
            },
        )
    }

    @Composable
    private fun Message(text: String) {
        Text(
            text,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.heightIn(max = 320.dp).verticalScroll(rememberScrollState()).testTag("prompt_message"),
        )
    }

    @Composable
    private fun TextDialog(pending: Pending, prompt: TextPrompt) {
        var text by remember { mutableStateOf(prompt.defaultValue.orEmpty()) }
        AlertDialog(
            onDismissRequest = { dismiss(pending) },
            modifier = dialogModifier("prompt_text"),
            title = { Text(appName()) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    prompt.message?.takeIf { it.isNotBlank() }?.let { Message(it) }
                    OutlinedTextField(
                        value = text,
                        onValueChange = { text = it },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth().testTag("prompt_field"),
                    )
                }
            },
            confirmButton = {
                TextButton(
                    onClick = { answer(pending, prompt.confirm(text), "text=$text") },
                    modifier = Modifier.testTag("prompt_ok"),
                ) { Text("OK") }
            },
            dismissButton = {
                TextButton(onClick = { dismiss(pending) }, modifier = Modifier.testTag("prompt_cancel")) {
                    Text("Cancel")
                }
            },
        )
    }

    /** One line of a choice list: an option, a group's label or a separator. */
    private data class ChoiceRow(val choice: Choice, val indent: Boolean, val header: Boolean)

    @Composable
    private fun ChoiceDialog(pending: Pending, prompt: ChoicePrompt) {
        val multiple = prompt.type == ChoicePrompt.Type.MULTIPLE
        val rows = remember(prompt) { rows(prompt.choices, indent = false) }
        val selected = remember(prompt) {
            mutableStateListOf<String>().apply { addAll(flatten(prompt.choices).filter { it.selected }.map { it.id }) }
        }
        val title = prompt.title?.takeIf { it.isNotBlank() } ?: prompt.message?.takeIf { it.isNotBlank() }
        AlertDialog(
            onDismissRequest = { dismiss(pending) },
            modifier = dialogModifier("prompt_choice"),
            title = title?.let { { Text(it) } },
            text = {
                LazyColumn(Modifier.heightIn(max = 420.dp)) {
                    items(rows) { row -> ChoiceLine(pending, prompt, row, multiple, selected) }
                }
            },
            confirmButton = {
                if (multiple) {
                    TextButton(
                        onClick = {
                            val chosen = flatten(prompt.choices).filter { it.id in selected }
                            answer(pending, prompt.confirm(chosen.toTypedArray()), "choices=${chosen.map { it.label }}")
                        },
                        modifier = Modifier.testTag("prompt_ok"),
                    ) { Text("OK") }
                }
            },
            dismissButton = {
                TextButton(onClick = { dismiss(pending) }, modifier = Modifier.testTag("prompt_cancel")) {
                    Text("Cancel")
                }
            },
        )
    }

    @Composable
    private fun ChoiceLine(
        pending: Pending,
        prompt: ChoicePrompt,
        row: ChoiceRow,
        multiple: Boolean,
        selected: MutableList<String>,
    ) {
        val choice = row.choice
        if (choice.separator) {
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            return
        }
        val label = choice.label.orEmpty()
        if (row.header) {
            Text(
                label,
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.primary,
                modifier = Modifier.padding(top = 12.dp, bottom = 4.dp),
            )
            return
        }
        val enabled = !choice.disabled
        val base = Modifier.fillMaxWidth().testTag("choice:$label")
        val modifier = if (multiple) {
            base.toggleable(
                value = choice.id in selected,
                enabled = enabled,
                role = Role.Checkbox,
                onValueChange = { on -> if (on) selected.add(choice.id) else selected.remove(choice.id) },
            )
        } else {
            base.clickable(enabled = enabled) { answer(pending, prompt.confirm(choice), "choice=$label") }
        }
        Row(
            modifier.padding(start = if (row.indent) 16.dp else 0.dp).heightIn(min = 48.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            when {
                multiple -> Checkbox(checked = choice.id in selected, onCheckedChange = null, enabled = enabled)
                prompt.type == ChoicePrompt.Type.SINGLE ->
                    RadioButton(selected = choice.selected, onClick = null, enabled = enabled)
            }
            Text(
                label,
                style = MaterialTheme.typography.bodyLarge,
                color = if (enabled) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.outline,
                modifier = Modifier.padding(start = 12.dp),
            )
        }
    }

    @OptIn(ExperimentalMaterial3Api::class)
    @Composable
    private fun DateTimeDialog(pending: Pending, prompt: DateTimePrompt) {
        val type = prompt.type
        val value = remember(prompt) { parseDateTime(type, prompt.defaultValue) }
        val min = remember(prompt) { parseDateTime(type, prompt.minValue)?.toLocalDate() }
        val max = remember(prompt) { parseDateTime(type, prompt.maxValue)?.toLocalDate() }
        var date by remember { mutableStateOf<LocalDate?>(null) }

        if (type == DateType.TIME || date != null) {
            val initial = value?.toLocalTime() ?: LocalTime.of(LocalTime.now().hour, 0)
            val state = rememberTimePickerState(
                initialHour = initial.hour,
                initialMinute = initial.minute,
                is24Hour = DateFormat.is24HourFormat(LocalContext.current),
            )
            AlertDialog(
                onDismissRequest = { dismiss(pending) },
                modifier = dialogModifier("prompt_time"),
                title = { Text(if (type == DateType.TIME) "Pick a time" else "Pick a time on $date") },
                text = { TimeInput(state) },
                confirmButton = {
                    TextButton(
                        onClick = {
                            val time = String.format(Locale.ROOT, "%02d:%02d", state.hour, state.minute)
                            val out = date?.let { "${it}T$time" } ?: time
                            answer(pending, prompt.confirm(out), "value=$out")
                        },
                        modifier = Modifier.testTag("prompt_ok"),
                    ) { Text("OK") }
                },
                dismissButton = {
                    Row {
                        TextButton(
                            onClick = { answer(pending, prompt.confirm(""), "cleared") },
                            modifier = Modifier.testTag("prompt_clear"),
                        ) { Text("Clear") }
                        TextButton(onClick = { dismiss(pending) }, modifier = Modifier.testTag("prompt_cancel")) {
                            Text("Cancel")
                        }
                    }
                },
            )
            return
        }

        val initial = value?.toLocalDate() ?: LocalDate.now()
        val years = listOfNotNull(initial.year, min?.year, max?.year)
        val state = rememberDatePickerState(
            initialSelectedDateMillis = if (value != null) initial.toEpochDay() * DAY_MS else null,
            initialDisplayedMonthMillis = initial.toEpochDay() * DAY_MS,
            yearRange = minOf(years.min(), 1900)..maxOf(years.max(), 2100),
            selectableDates = object : SelectableDates {
                override fun isSelectableDate(utcTimeMillis: Long): Boolean {
                    val day = LocalDate.ofEpochDay(Math.floorDiv(utcTimeMillis, DAY_MS))
                    return (min == null || !day.isBefore(min)) && (max == null || !day.isAfter(max))
                }

                override fun isSelectableYear(year: Int) =
                    (min == null || year >= min.year) && (max == null || year <= max.year)
            },
        )
        DatePickerDialog(
            onDismissRequest = { dismiss(pending) },
            modifier = dialogModifier("prompt_date"),
            confirmButton = {
                TextButton(
                    onClick = {
                        val picked = state.selectedDateMillis?.let { LocalDate.ofEpochDay(Math.floorDiv(it, DAY_MS)) }
                            ?: return@TextButton
                        if (type == DateType.DATETIME_LOCAL) {
                            date = picked
                        } else {
                            val out = formatDate(type, picked)
                            answer(pending, prompt.confirm(out), "value=$out")
                        }
                    },
                    enabled = state.selectedDateMillis != null,
                    modifier = Modifier.testTag("prompt_ok"),
                ) { Text(if (type == DateType.DATETIME_LOCAL) "Next" else "OK") }
            },
            dismissButton = {
                Row {
                    TextButton(
                        onClick = { answer(pending, prompt.confirm(""), "cleared") },
                        modifier = Modifier.testTag("prompt_clear"),
                    ) { Text("Clear") }
                    TextButton(onClick = { dismiss(pending) }, modifier = Modifier.testTag("prompt_cancel")) {
                        Text("Cancel")
                    }
                }
            },
        ) {
            DatePicker(
                state = state,
                title = {
                    Text(
                        when (type) {
                            DateType.MONTH -> "Pick a month (any day in it)"
                            DateType.WEEK -> "Pick a week (any day in it)"
                            else -> "Pick a date"
                        },
                        modifier = Modifier.padding(start = 24.dp, end = 12.dp, top = 16.dp),
                    )
                },
            )
        }
    }

    companion object {
        private const val DAY_MS = 86_400_000L
        private const val UPLOADS = "uploads"

        /** Deletes copies of earlier uploads. Call at process start. */
        fun clearUploads(context: Context) {
            File(context.cacheDir, UPLOADS).deleteRecursively()
        }

        private fun copyToCache(context: Context, uri: Uri): File? = try {
            val name = displayName(context, uri)?.replace(Regex("[/\\u0000]"), "_")?.takeIf { it.isNotBlank() }
                ?: "upload"
            val dir = File(File(context.cacheDir, UPLOADS), UUID.randomUUID().toString()).apply { mkdirs() }
            val file = File(dir, name)
            val input = context.contentResolver.openInputStream(uri) ?: error("no stream for $uri")
            input.use { src -> file.outputStream().use { src.copyTo(it) } }
            file
        } catch (e: Exception) {
            Log.e(TAG, "copying ${forLog(uri)} failed: $e")
            null
        }

        private fun displayName(context: Context, uri: Uri): String? {
            if (uri.scheme == "content") {
                try {
                    context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                        ?.use { c -> if (c.moveToFirst()) return c.getString(0) }
                } catch (e: Exception) {
                    Log.w(TAG, "no display name for ${forLog(uri)}: $e")
                }
            }
            return uri.lastPathSegment?.substringAfterLast('/')
        }

        /** MIME types for the picker from `accept`: types, and extensions mapped to types. */
        fun mimeTypes(accept: Array<String>?): List<String> = accept.orEmpty()
            .map { it.trim().lowercase(Locale.ROOT) }
            .mapNotNull {
                when {
                    it.isEmpty() -> null
                    it.startsWith(".") -> MimeTypeMap.getSingleton().getMimeTypeFromExtension(it.drop(1))
                    "/" in it -> it
                    else -> null
                }
            }
            .distinct()

        private fun oneLine(s: String?) = s.orEmpty().replace(Regex("\\s+"), " ").take(200)

        private fun flatten(choices: Array<Choice>?): List<Choice> =
            choices.orEmpty().flatMap { c -> if (c.items != null) flatten(c.items) else listOf(c) }
                .filter { !it.separator }

        private fun rows(choices: Array<Choice>?, indent: Boolean): List<ChoiceRow> =
            choices.orEmpty().flatMap { c ->
                val items = c.items
                if (items != null) {
                    listOf(ChoiceRow(c, indent, header = true)) + rows(items, indent = true)
                } else {
                    listOf(ChoiceRow(c, indent, header = false))
                }
            }

        private fun dateTypeName(type: Int) = when (type) {
            DateType.DATE -> "date"
            DateType.MONTH -> "month"
            DateType.WEEK -> "week"
            DateType.TIME -> "time"
            DateType.DATETIME_LOCAL -> "datetime-local"
            else -> "type$type"
        }

        /**
         * An input's value (or min/max) as a date-time: a month is its first
         * day, a week its Monday, a time is on the epoch day. Null if empty
         * or malformed.
         */
        fun parseDateTime(type: Int, value: String?): LocalDateTime? {
            if (value.isNullOrBlank()) return null
            return try {
                when (type) {
                    DateType.DATE -> LocalDate.parse(value).atStartOfDay()
                    DateType.MONTH -> YearMonth.parse(value).atDay(1).atStartOfDay()
                    DateType.WEEK -> {
                        val (year, week) = value.split("-W", "-w").map { it.toInt() }
                        LocalDate.of(year, 6, 1)
                            .with(IsoFields.WEEK_BASED_YEAR, year.toLong())
                            .with(IsoFields.WEEK_OF_WEEK_BASED_YEAR, week.toLong())
                            .with(DayOfWeek.MONDAY)
                            .atStartOfDay()
                    }
                    DateType.TIME -> LocalTime.parse(value).atDate(LocalDate.ofEpochDay(0))
                    else -> LocalDateTime.parse(value)
                }
            } catch (e: Exception) {
                Log.w(TAG, "unparsable ${dateTypeName(type)} value ${forLog(value)}: $e")
                null
            }
        }

        /** The input value for a picked day. */
        fun formatDate(type: Int, date: LocalDate): String = when (type) {
            DateType.MONTH -> YearMonth.from(date).toString()
            DateType.WEEK -> String.format(
                Locale.ROOT,
                "%04d-W%02d",
                date.get(IsoFields.WEEK_BASED_YEAR),
                date.get(IsoFields.WEEK_OF_WEEK_BASED_YEAR),
            )
            else -> date.toString()
        }
    }
}
