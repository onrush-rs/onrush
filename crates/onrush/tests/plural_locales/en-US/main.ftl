snoozes = { $n ->
    [one] { $n } snooze
   *[other] { $n } snoozes
}
