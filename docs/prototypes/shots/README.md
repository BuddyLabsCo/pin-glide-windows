# Windows UI prototype screenshots

Open the [interactive prototype](../ui-tool/index.html) to reproduce the views below.
The 107 PNGs show application windows and interaction states at 2× scale.
Capture the window frame or SMS stack without the browser's preview controls.
Open the [welcome](../ui-tool/welcome.html), [first pairing](../ui-tool/pairing.html),
[add-device flow](../ui-tool/add-phone.html), and [SMS motion demo](../ui-tool/messages-motion.html)
in a browser to review their animations and transitions.

| Area | PNGs | Coverage |
| --- | ---: | --- |
| [Welcome](welcome/) | 2 | Before and after the sample SMS arrives |
| [First pairing](pairing/) | 19 | QR preparation, waiting, confirmation, connection, failure, cancellation, and completion. Includes each name preset before submission, all validation errors, and the device list after saving. |
| [Add a device](add-phone/) | 16 | QR and pairing states, including completion with the same name validation cases and the updated device list after saving |
| [Main window](main/) | 37 | All device list states, expanded rows, name validation, save, scrolling, and deletion of a device that needs to pair again |
| [Settings](settings/) | 24 | General settings, duration edits and save failure, AI entry, disabled and Built-in states, Custom editing, validation, key visibility and automatic saving |
| [SMS popups](messages/) | 8 | Original alone, extraction, success, no result, concurrent processing, long code with ellipsis and both ends of a scrolling message |
| [Tray menu](tray/) | 1 | Open Pin Glide, Settings, and Exit |

Follow the [Settings entry](settings/settings-default.png) to the
[AI switch](settings/settings-ai-off.png), [Built-in](settings/settings-ai-builtin.png)
or [Custom configuration](settings/settings-ai-custom-saved.png). The revealed
key is the synthetic value supplied by the prototype.

See inline save failures for the [AI switch](settings/settings-ai-switch-save-failed.png),
[model source](settings/settings-ai-source-save-failed.png) and
[Custom fields](settings/settings-ai-custom-save-failed.png).

Compare [extraction](messages/sms-loading.png), [success](messages/sms-otp.png),
[no result](messages/sms-no-result.png) and [concurrent messages](messages/sms-concurrent.png).
Use the first button in the [motion demo](../ui-tool/messages-motion.html)
to replay the transition.

Pairing filenames distinguish the selected input (`-input-`) from the result of
clicking Finish (`-error-`). Main window filenames identify the expanded row
(`-edit-row-`) or the error shown after clicking Save (`-edit-error-`).
The invalid-character cases exercise the prototype's Unicode validation with
an unpaired surrogate inserted into the field.
