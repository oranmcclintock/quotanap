# Re-record assets/demo.gif with:
#   vhs assets/demo.tape

Output assets/demo.gif

Set Shell "bash"
Set FontSize 15
Set Width 1100
Set Height 620
Set Padding 20
Set Theme "Catppuccin Mocha"
Set TypingSpeed 40ms
Set PlaybackSpeed 1.0

# 1. Weekly quota plan (0 tokens)
Type "quotanap plan"
Enter
Sleep 2.5s

# 2. Launch live TUI with weekly pacing and KV-cache heartbeat
#    Shows live CACHE: countdown, 0-token /compact nudge, and clean Red-zone handoff
Type "quotanap -d . --pace --keep-cache-warm"
Enter
Sleep 4s

# Show CACHE: countdown ticking while a long build/test runs
Sleep 3.5s

# Pause briefly on 0-token /compact nudge + clean Red-zone handoff state
Sleep 3.5s

# Clean exit
Type "q"
Sleep 1s
