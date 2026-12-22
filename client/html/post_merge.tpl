<div class='post-merge'>
    <form>
        <ul class='input'>
            <li class='post-mirror'>
                <div class='left-post-container'></div>
                <div class='right-post-container'></div>
            </li>

            <li>
                <p>Tags, sources, pools, relations, scores, favorites, comments
                and descriptions will be merged, and the most restrictive safety
                will be kept. All other properties need to be handled manually.</p>

                <%= ctx.makeCheckbox({
                    name: 'merge-notes',
                    text: 'Also copy the notes of the removed post (only if both show the same image).',
                }) %>
            </li>

            <li>
                <%= ctx.makeCheckbox({required: true, text: 'I confirm that I want to merge these posts.'}) %>
            </li>
        </ul>

        <div class='messages'></div>

        <div class='buttons'>
            <input type='submit' value='Merge posts'/>
        </div>
    </form>
</div>
