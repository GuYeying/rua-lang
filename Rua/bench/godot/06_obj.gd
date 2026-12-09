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
class P:
	var x: int = 0
	var y: int = 0

func _run(n: int) -> int:
	var p := P.new()
	var i: int = 0
	while i < n:
		p.x = p.x + 1
		p.y = p.y + 2
		i += 1
	return p.x + p.y