extends SceneTree

func _init() -> void:
	var n: int = int(OS.get_cmdline_user_args()[0])
	var best: float = 1e20
	var v = null
	for r in 3:
		var t0: int = Time.get_ticks_usec()
		v = _run(n)
		var dt: float = float(Time.get_ticks_usec() - t0) / 1000.0
		if dt < best:
			best = dt
	print("best %.2f ms  value %s" % [best, str(v)])
	quit()
func _run(n: int) -> int:
	var a: Array[int] = []
	var i: int = 0
	while i < n:
		a.append(i)
		i += 1
	var s: int = 0
	i = 0
	while i < n:
		s += a[i]
		i += 1
	return s