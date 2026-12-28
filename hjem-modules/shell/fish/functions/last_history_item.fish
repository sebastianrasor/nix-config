function last_history_item
    if test (count $history) -gt 0
        echo $history[1]
    end
end
