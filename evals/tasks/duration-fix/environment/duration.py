def format_duration(seconds):
    hours, remainder = divmod(seconds, 3600)
    minutes, seconds = divmod(remainder, 60)
    return f"{hours % 24:02d}:{minutes:02d}:{seconds:02d}"
