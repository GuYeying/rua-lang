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
func _fib(x: int) -> int:
	if x < 2:
		return x
	return _fib(x - 1) + _fib(x - 2)

func _run(n: int) -> int:
	return _fib(n)